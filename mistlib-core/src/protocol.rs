//! Library releases, overlay codecs and persistent layouts advance independently.
//! Only signed, validated Nostr discovery events can establish a protocol pin.

use crate::signaling::capabilities::TRANSPORT_ICE_QUIC_V1;
use crate::types::NodeId;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::sync::RwLock;
use web_time::{Duration, Instant};

pub const LIBRARY_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const WIRE_GENERATION: u32 = 4;
pub const MIN_WIRE_GENERATION: u32 = 4;
pub const STORAGE_FORMAT_GENERATION: u32 = 1;
/// Published builds without an announcement use the v4 varint envelope.
const LEGACY_GENERATION: u32 = 4;
pub const RELIABLE_UNORDERED_V1: &str = "ru1";
pub const TAG_PROTOCOL: &str = "mistproto";
/// Broadcast, signed, and deliberately anonymous: the tag never names the
/// peer whose announcement prompted this one.
pub(crate) const TAG_PROFILE_REPLY: &str = "mistproto_reply";
const PROFILE_REPLY_INTERVAL: Duration = Duration::from_secs(10);
/// Bound on remote identities tracked per room. Anyone holding the (public) invite can
/// mint identities, so the tables must not grow without limit. When full, a peer
/// that is not an active refusal is forgotten first. ND peers must advertise
/// again if their pin is forgotten.
pub const MAX_TRACKED_IDENTITIES: usize = 1024;

/// The two ND tokens describe one mandatory room profile. Unlike an optional
/// transport, it must never be negotiated down to an empty intersection.
#[derive(Debug, PartialEq, Eq)]
enum SpatialProfile<'a> {
    Legacy3d,
    Nd(&'a str, &'a str),
    Invalid,
}

fn nd_token(name: &str) -> bool {
    name.get(..2).is_some_and(|s| s.eq_ignore_ascii_case("nd"))
}

impl<'a> SpatialProfile<'a> {
    fn parse(features: &'a [String]) -> Self {
        let mut dim = None;
        let mut profile = None;
        for name in features.iter().filter(|f| nd_token(f)) {
            if let Some(n) = name.strip_prefix("nd1.") {
                if dim.is_some()
                    || n.starts_with('0')
                    || !n.bytes().all(|c| c.is_ascii_digit())
                    || n.parse::<u32>().is_err()
                {
                    return Self::Invalid;
                }
                dim = Some(name.as_str());
            } else if let Some(hash) = name.strip_prefix("ndp.") {
                if profile.is_some()
                    || hash.len() != 12
                    || !hash
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                {
                    return Self::Invalid;
                }
                profile = Some(name.as_str());
            } else {
                return Self::Invalid;
            }
        }
        match (dim, profile) {
            (None, None) => Self::Legacy3d,
            (Some(n), Some(p)) => Self::Nd(n, p),
            _ => Self::Invalid,
        }
    }
}

impl fmt::Display for SpatialProfile<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Legacy3d => f.write_str("legacy 3D"),
            Self::Nd(n, p) => write!(f, "{n} {p}"),
            Self::Invalid => f.write_str("invalid or conflicting ND features"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Announcement {
    pub wire_generation: u32,
    pub min_wire_generation: u32,
    pub library_version: String,
    pub features: Vec<String>,
}

impl Announcement {
    /// iq1 must follow the actual transport advertisement, including media restrictions.
    pub fn local(transports: &[&str]) -> Self {
        let mut features = vec![RELIABLE_UNORDERED_V1.to_owned()];
        if transports.contains(&TRANSPORT_ICE_QUIC_V1) {
            features.push(TRANSPORT_ICE_QUIC_V1.to_owned());
        }
        Self {
            wire_generation: WIRE_GENERATION,
            min_wire_generation: MIN_WIRE_GENERATION,
            library_version: LIBRARY_VERSION.into(),
            features,
        }
    }

    pub(crate) fn tag(&self) -> Vec<String> {
        let mut tag = vec![
            TAG_PROTOCOL.to_owned(),
            self.wire_generation.to_string(),
            self.min_wire_generation.to_string(),
            self.library_version.clone(),
        ];
        tag.extend(self.features.iter().cloned());
        tag
    }

    /// A repeated tag is ambiguous. Never combine fields from different tags.
    pub fn from_tags(tags: &[Vec<String>]) -> Option<Self> {
        let mut matches = tags
            .iter()
            .filter(|tag| tag.first().is_some_and(|s| s == TAG_PROTOCOL));
        let tag = matches.next()?;
        let result = Self::parse_tag(tag).filter(|_| matches.next().is_none());
        if result.is_none() {
            tracing::debug!("ignoring malformed mistproto discovery tag");
        }
        result
    }

    fn parse_tag(tag: &[String]) -> Option<Self> {
        let [_, max, min, version, features @ ..] = tag else {
            return None;
        };
        // The existing event shape limit is eight fields including the tag name.
        if features.len() > 4
            || version.is_empty()
            || version.len() > 64
            || !version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
            || features.iter().enumerate().any(|(i, name)| {
                name.is_empty()
                    || name.len() > 16
                    || features[..i].contains(name)
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
        {
            return None;
        }
        let generation = |s: &str| {
            if s.len() > 10 || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse::<u32>().ok()
        };
        let wire_generation = generation(max)?;
        let min_wire_generation = generation(min)?;
        if min_wire_generation == 0 || min_wire_generation > wire_generation {
            return None;
        }
        Some(Self {
            wire_generation,
            min_wire_generation,
            library_version: version.clone(),
            features: features.to_vec(),
        })
    }
}

impl fmt::Display for Announcement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "wire generation {}..{} (mistlib {})",
            self.min_wire_generation, self.wire_generation, self.library_version
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IncompatibilityReason {
    NoOverlap {
        local: Announcement,
        remote: Announcement,
    },
    Downgrade {
        pinned: Announcement,
        remote: Option<Announcement>,
    },
    SpatialProfile {
        local: String,
        remote: String,
    },
}

impl fmt::Display for IncompatibilityReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoOverlap { local, remote } => {
                write!(f, "peer speaks {remote}, this build speaks {local}. ")?;
                if remote.min_wire_generation > local.wire_generation {
                    write!(
                        f,
                        "Upgrade this build to support wire generation {} or later.",
                        remote.min_wire_generation
                    )
                } else {
                    write!(
                        f,
                        "Upgrade the peer to support wire generation {} or later.",
                        local.min_wire_generation
                    )
                }
            }
            Self::Downgrade { pinned, remote } => {
                write!(f, "Refused downgrade from pinned {pinned} to ")?;
                match remote {
                    Some(range) => write!(f, "{range}")?,
                    None => f.write_str("a missing or invalid announcement")?,
                }
                f.write_str(". Restart the peer with a fresh signaling identity.")
            }
            Self::SpatialProfile { local, remote } => write!(
                f,
                "Room spatial profile mismatch (local {local}, peer {remote}). Use matching dimensions and room settings."
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Compatible {
        generation: u32,
        features: Vec<String>,
    },
    Legacy {
        generation: u32,
    },
    Incompatible {
        reason: IncompatibilityReason,
    },
}

impl Decision {
    fn spatial_mismatch(local: &Announcement, remote: impl ToString) -> Self {
        Self::Incompatible {
            reason: IncompatibilityReason::SpatialProfile {
                local: SpatialProfile::parse(&local.features).to_string(),
                remote: remote.to_string(),
            },
        }
    }

    pub(crate) fn unannounced() -> Self {
        if (MIN_WIRE_GENERATION..=WIRE_GENERATION).contains(&LEGACY_GENERATION) {
            Self::Legacy {
                generation: LEGACY_GENERATION,
            }
        } else {
            negotiate(&Announcement::local(&[]), None)
        }
    }

    pub fn can_connect(&self) -> bool {
        !matches!(self, Self::Incompatible { .. })
    }

    /// This is an additional gate. The link must still negotiate the feature itself.
    pub fn permits(&self, feature: &str) -> bool {
        match self {
            Self::Legacy { .. } => matches!(feature, RELIABLE_UNORDERED_V1 | TRANSPORT_ICE_QUIC_V1),
            Self::Compatible { features, .. } => features.iter().any(|name| name == feature),
            Self::Incompatible { .. } => false,
        }
    }
}

pub fn negotiate(local: &Announcement, remote: Option<&Announcement>) -> Decision {
    let legacy;
    let remote = match remote {
        Some(remote) => remote,
        None if (local.min_wire_generation.max(MIN_WIRE_GENERATION)..=local.wire_generation)
            .contains(&LEGACY_GENERATION) =>
        {
            if SpatialProfile::parse(&local.features) != SpatialProfile::Legacy3d {
                return Decision::spatial_mismatch(local, "missing or invalid announcement");
            }
            return Decision::Legacy {
                generation: LEGACY_GENERATION,
            };
        }
        None => {
            legacy = Announcement {
                min_wire_generation: LEGACY_GENERATION,
                wire_generation: LEGACY_GENERATION,
                library_version: "unknown, legacy".into(),
                features: Vec::new(),
            };
            &legacy
        }
    };
    let generation = local.wire_generation.min(remote.wire_generation);
    let floor = MIN_WIRE_GENERATION
        .max(local.min_wire_generation)
        .max(remote.min_wire_generation);
    if generation < floor {
        return Decision::Incompatible {
            reason: IncompatibilityReason::NoOverlap {
                local: local.clone(),
                remote: remote.clone(),
            },
        };
    }
    let theirs = SpatialProfile::parse(&remote.features);
    if theirs == SpatialProfile::Invalid || theirs != SpatialProfile::parse(&local.features) {
        return Decision::spatial_mismatch(local, theirs);
    }
    let features = local
        .features
        .iter()
        .filter(|feature| remote.features.contains(feature))
        .cloned()
        .collect();
    Decision::Compatible {
        generation,
        features,
    }
}

#[derive(Debug)]
struct Peer {
    pinned: Option<Announcement>,
    decision: Decision,
    warned: bool,
    profile_reply_checked: bool,
}

#[derive(Default, Debug)]
struct Room {
    peers: HashMap<String, Peer>,
    active_nd_keys: HashSet<String>,
    last_profile_reply: Option<Instant>,
    // Retain the last authenticated binding across discovery TTL expiry. Overlay
    // signaling can still arrive after the relay route has expired.
    bindings: HashMap<NodeId, String>,
}

/// Only a verified standalone advertisement can prompt re-announcement.
/// A Request with an attached discovery is never a trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoveryAdmission {
    Admit,
    Refuse,
    RefuseAndAnnounce,
}

impl Room {
    fn make_room_for_peer(&mut self) -> bool {
        if self.peers.len() < MAX_TRACKED_IDENTITIES {
            return true;
        }
        let mut idle = self
            .peers
            .iter()
            .filter(|(key, _)| !self.active_nd_keys.contains(*key));
        let victim = idle
            .clone()
            .find(|(_, peer)| peer.decision.can_connect())
            .or_else(|| idle.next())
            .map(|(key, _)| key.clone());
        let Some(key) = victim else { return false };
        self.peers.remove(&key);
        true
    }
}

// Kept across clear() so early offers and overlay-only introductions cannot
// race the first discovery event. The profile and ping tracker always share
// the same lifetime, independent of the remote identity cache.
#[derive(Debug)]
struct NdSession {
    features: [String; 2],
    pings: Arc<crate::stats::PingTracker>,
}

/// Shared by the discovery table, transport admission and synchronous diagnostics.
/// A room change clears it. Local identity recovery keeps the remote pins.
#[derive(Default, Debug)]
pub struct PeerProtocols(RwLock<Room>, Option<NdSession>);

impl PeerProtocols {
    pub(crate) fn new(nd_features: Option<[String; 2]>) -> Self {
        Self(
            RwLock::default(),
            nd_features.map(|features| NdSession {
                features,
                pings: Arc::default(),
            }),
        )
    }

    pub(crate) fn nd_pings(&self) -> Option<&Arc<crate::stats::PingTracker>> {
        self.1.as_ref().map(|nd| &nd.pings)
    }

    pub fn requires_nd(&self) -> bool {
        self.1.is_some()
    }

    /// Refresh from the actual transport snapshot. A stream of new
    /// identities must not displace the pins of established ND links.
    pub(crate) fn protect_nd_links(&self, connected: &[NodeId]) {
        let mut room = self.0.write().unwrap();
        room.active_nd_keys = connected
            .iter()
            .filter_map(|id| room.bindings.get(id).cloned())
            .collect();
    }

    /// Hot path for ND coordinates and candidate selection. Only a bound
    /// identity with a current positive decision can authorize a position.
    pub(crate) fn admits_nd_node(&self, node: &NodeId) -> bool {
        let room = self.0.read().unwrap();
        self.requires_nd()
            && room
                .bindings
                .get(node)
                .and_then(|key| room.peers.get(key))
                .is_some_and(|peer| peer.decision.can_connect())
    }

    /// Match an introduction to a signed advertisement we already received.
    /// The short value never establishes a NodeId binding or grants admission.
    pub(crate) fn nd_lookup_tag(&self, key: &str) -> Option<u64> {
        use sha2::{Digest, Sha256};
        let [_, profile] = &self.1.as_ref()?.features;
        let mut hash = Sha256::new();
        hash.update(b"mistlib-nd-lookup-v1\0");
        hash.update(profile.as_bytes());
        hash.update(key.as_bytes());
        let tag = u64::from_le_bytes(hash.finalize()[..8].try_into().unwrap());
        Some(tag.max(1))
    }

    pub(crate) fn nd_introduction_tag(&self, node: &NodeId) -> Option<u64> {
        let room = self.0.read().unwrap();
        let key = room.bindings.get(node)?;
        if !room.peers.get(key)?.decision.can_connect() {
            return None;
        }
        self.nd_lookup_tag(key)
    }

    pub fn announcement(&self, transports: &[&str]) -> Announcement {
        let mut announcement = Announcement::local(transports);
        if let Some(nd) = &self.1 {
            announcement.features.extend(nd.features.iter().cloned());
        }
        announcement
    }

    /// A later joiner can miss our ephemeral advertisement and cannot see
    /// why we refused its profile. Give it one chance to learn ours. Replies
    /// never elicit replies. All identities share the same per-room budget.
    pub fn observe_discovery(
        &self,
        key: &str,
        transports: &[&str],
        tags: &[Vec<String>],
        now: Instant,
    ) -> DiscoveryAdmission {
        let local = self.announcement(transports);
        if self.observe(key, &local, tags) {
            return DiscoveryAdmission::Admit;
        }
        let mut room = self.0.write().unwrap();
        let Some(peer) = room.peers.get_mut(key) else {
            return DiscoveryAdmission::Refuse;
        };
        if peer.profile_reply_checked
            || !matches!(
                peer.decision,
                Decision::Incompatible {
                    reason: IncompatibilityReason::SpatialProfile { .. }
                }
            )
            || SpatialProfile::parse(&local.features) == SpatialProfile::Invalid
            || peer
                .pinned
                .as_ref()
                .is_none_or(|pin| SpatialProfile::parse(&pin.features) == SpatialProfile::Invalid)
        {
            return DiscoveryAdmission::Refuse;
        }
        peer.profile_reply_checked = true;
        if tags
            .iter()
            .any(|tag| tag.first().is_some_and(|field| field == TAG_PROFILE_REPLY))
            || room
                .last_profile_reply
                .is_some_and(|last| now.saturating_duration_since(last) < PROFILE_REPLY_INTERVAL)
        {
            return DiscoveryAdmission::Refuse;
        }
        room.last_profile_reply = Some(now);
        DiscoveryAdmission::RefuseAndAnnounce
    }

    /// Call after verifying signature, room proof and replay checks.
    pub fn observe(&self, key: &str, local: &Announcement, tags: &[Vec<String>]) -> bool {
        self.record(key, local, Some(tags))
    }

    /// A verified message without a discovery can use an existing decision.
    /// Report an unknown ND sender as missing its announcement, without
    /// replacing an earlier refusal (e.g. a wire generation mismatch).
    pub fn allows_message_without_discovery(&self, key: &str) -> bool {
        let allowed = self.allows_identity(key);
        if allowed || !self.requires_nd() {
            return allowed;
        }
        self.record(key, &self.announcement(&[]), None)
    }

    fn record(&self, key: &str, local: &Announcement, discovery: Option<&[Vec<String>]>) -> bool {
        let tags = discovery.unwrap_or_default();
        let remote = Announcement::from_tags(tags);
        let mut room = self.0.write().unwrap();
        let existing = room.peers.get(key);
        if discovery.is_none() {
            if let Some(peer) = existing {
                return peer.decision.can_connect();
            }
        }
        let downgrade = existing
            .and_then(|peer| peer.pinned.as_ref())
            .filter(|pin| {
                remote.as_ref().is_none_or(|new| {
                    new.wire_generation < pin.wire_generation
                        || new.min_wire_generation < pin.min_wire_generation
                })
            });
        let (pinned, decision) = if let Some(pin) = downgrade {
            (
                Some(pin.clone()),
                Decision::Incompatible {
                    reason: IncompatibilityReason::Downgrade {
                        pinned: pin.clone(),
                        remote,
                    },
                },
            )
        } else {
            let mut decision = negotiate(local, remote.as_ref());
            // A malformed tag normally takes the legacy path. A repeated or
            // malformed ND advertisement must not look like legacy 3D.
            if matches!(decision, Decision::Legacy { .. })
                && tags.iter().any(|t| {
                    t.first().is_some_and(|s| s == TAG_PROTOCOL)
                        && t.iter().skip(1).any(|f| nd_token(f))
                })
            {
                decision = Decision::spatial_mismatch(local, SpatialProfile::Invalid);
            }
            // No state to pin for a legacy peer. If the local floor ever rises
            // above generation 4, keep and report that refusal as usual.
            if matches!(decision, Decision::Legacy { .. }) {
                return existing.is_none_or(|peer| peer.decision.can_connect());
            }
            (remote, decision)
        };
        let warned = existing.is_some_and(|peer| peer.warned);
        let profile_reply_checked = existing.is_some_and(|peer| peer.profile_reply_checked);
        let allowed = decision.can_connect();
        let warning = match &decision {
            Decision::Incompatible { reason } if !warned => Some(reason.to_string()),
            _ => None,
        };
        if !room.peers.contains_key(key) && !room.make_room_for_peer() {
            return false;
        }
        room.peers.insert(
            key.to_owned(),
            Peer {
                pinned,
                decision,
                warned: warned || !allowed,
                profile_reply_checked,
            },
        );
        drop(room);
        if let Some(reason) = warning {
            tracing::warn!(signaling_pubkey = key, "Incompatible peer: {reason}");
        }
        allowed
    }

    pub fn allows_identity(&self, key: &str) -> bool {
        self.0.read().unwrap().peers.get(key).map_or_else(
            || !self.requires_nd() && Decision::unannounced().can_connect(),
            |peer| peer.decision.can_connect(),
        )
    }

    pub(crate) fn bind(&self, node: &NodeId, key: &str) {
        let mut room = self.0.write().unwrap();
        if !room.bindings.contains_key(node) && room.bindings.len() >= MAX_TRACKED_IDENTITIES {
            let victim = room
                .bindings
                .iter()
                .find(|(_, key)| !room.active_nd_keys.contains(*key))
                .map(|(id, _)| id.clone());
            let Some(victim) = victim else { return };
            room.bindings.remove(&victim);
        }
        room.bindings.insert(node.clone(), key.to_owned());
    }

    pub(crate) fn clear(&self) {
        *self.0.write().unwrap() = Room::default();
    }

    pub fn decision(&self, node: &NodeId) -> Option<Decision> {
        let room = self.0.read().unwrap();
        room.bindings
            .get(node)
            .and_then(|key| room.peers.get(key))
            .map(|peer| peer.decision.clone())
            .or_else(|| {
                self.requires_nd()
                    .then(|| negotiate(&self.announcement(&[]), None))
            })
    }

    /// The authenticated signaling identity bound to `node`, and whether that
    /// peer is a legacy (unannounced) build. A peer that never published a
    /// `mistproto` announcement has no pinned entry: [`Self::observe`] keeps no
    /// state for legacy peers, so "bound but not pinned" (or an explicit
    /// `Decision::Legacy`) reads as legacy. That also covers an announcing peer
    /// whose announcement this table has not observed; such a peer restarts its
    /// stream at seq 1, so the continuation never matches it. Returns `None`
    /// while no binding is known. ND rooms require a compatible announcement
    /// and cannot use the legacy fallback, even if the pin was evicted.
    ///
    /// Used to decide whether the unbroken-legacy-stream continuation
    /// (`overlay/router/continuation.rs`) may apply. A peer whose pin was evicted
    /// from the bounded table (>1024 identities in one room) reads as legacy here;
    /// such a peer restarts its stream at seq 1 itself, so the continuation (which
    /// requires seq == the recorded cursor > 1) simply never matches.
    pub fn identity(&self, node: &NodeId) -> Option<(String, bool)> {
        let room = self.0.read().unwrap();
        let key = room.bindings.get(node)?;
        if self.requires_nd() {
            return room
                .peers
                .get(key)?
                .decision
                .can_connect()
                .then(|| (key.clone(), false));
        }
        let legacy = room
            .peers
            .get(key)
            .is_none_or(|peer| matches!(peer.decision, Decision::Legacy { .. }));
        Some((key.clone(), legacy))
    }

    pub fn incompatible_peers(&self, room_id: &str) -> Vec<IncompatiblePeer> {
        let room = self.0.read().unwrap();
        room.peers
            .iter()
            .filter_map(|(key, peer)| {
                let Decision::Incompatible { reason } = &peer.decision else {
                    return None;
                };
                Some(IncompatiblePeer {
                    room_id: room_id.into(),
                    signaling_pubkey: key.clone(),
                    reason: reason.to_string(),
                })
            })
            .collect()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IncompatiblePeer {
    room_id: String,
    signaling_pubkey: String,
    reason: String,
}

pub fn diagnostics(transports: &[&str], incompatible: Vec<IncompatiblePeer>) -> serde_json::Value {
    let mut info = serde_json::json!(Announcement::local(transports));
    info["storageFormatGeneration"] = STORAGE_FORMAT_GENERATION.into();
    info["incompatiblePeers"] = serde_json::json!(incompatible);
    info
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signaling::nostr::DiscoveryTable;

    fn remote(min: u32, max: u32) -> Announcement {
        Announcement {
            wire_generation: max,
            min_wire_generation: min,
            library_version: "0.9.0".into(),
            features: vec!["future".into(), RELIABLE_UNORDERED_V1.into()],
        }
    }

    fn nd_peers() -> PeerProtocols {
        PeerProtocols::new(Some(["nd1.37".into(), "ndp.01abcdef2345".into()]))
    }

    #[test]
    fn nd_profile_reply_is_one_shot_per_key_with_a_shared_room_budget() {
        use DiscoveryAdmission::*;
        let now = Instant::now();
        let later = now + PROFILE_REPLY_INTERVAL;
        let peers = nd_peers();
        let nd = peers.announcement(&[]).tag();
        let legacy = Announcement::local(&[]).tag();
        let ordinary = [legacy.clone()];
        let reply = [legacy.clone(), vec![TAG_PROFILE_REPLY.into(), "1".into()]];
        let mut invalid = legacy.clone();
        invalid.push("nd1.7".into());
        assert_eq!(peers.observe_discovery("no-tag", &[], &[], now), Refuse);
        assert_eq!(
            peers.observe_discovery("partial", &[], &[invalid], now),
            Refuse
        );
        assert_eq!(
            peers.observe_discovery("duplicate", &[], &[nd.clone(), nd.clone()], now),
            Refuse
        );
        assert_eq!(
            peers.observe_discovery("future", &[], &[remote(5, 5).tag()], now),
            Refuse
        );
        assert_eq!(
            peers.observe_discovery("future", &[], &ordinary, now),
            Refuse
        );
        assert_eq!(
            peers.observe_discovery("matching", &[], std::slice::from_ref(&nd), now),
            Admit
        );
        assert_eq!(peers.observe_discovery("reply", &[], &reply, now), Refuse);
        assert_eq!(
            peers.observe_discovery("reply", &[], &ordinary, now),
            Refuse
        );
        assert_eq!(
            peers.observe_discovery("one", &[], &ordinary, now),
            RefuseAndAnnounce
        );
        assert_eq!(peers.observe_discovery("two", &[], &ordinary, now), Refuse);
        assert_eq!(
            peers.observe_discovery("one", &[], &ordinary, later),
            Refuse
        );
        assert_eq!(
            peers.observe_discovery("two", &[], &ordinary, later),
            Refuse
        );
        assert_eq!(
            peers.observe_discovery("three", &[], &ordinary, later),
            RefuseAndAnnounce
        );
        peers.clear();
        assert_eq!(
            peers.observe_discovery("one", &[], &ordinary, later),
            RefuseAndAnnounce
        );
        let peers = PeerProtocols::default();
        assert_eq!(peers.observe_discovery("old", &[], &[], now), Admit);
        assert_eq!(
            peers.observe_discovery("regular", &[], &ordinary, now),
            Admit
        );
        assert_eq!(
            peers.observe_discovery("nd", &[], &[nd], now),
            RefuseAndAnnounce
        );
    }

    #[test]
    fn nd_requires_both_tokens_but_preserves_optional_transport_negotiation() {
        let peers = nd_peers();
        let native = peers.announcement(&[TRANSPORT_ICE_QUIC_V1]);
        let mut browser = peers.announcement(&[]);
        assert_eq!(native.tag().len(), 8);
        assert_eq!(
            Announcement::from_tags(&[native.tag()]),
            Some(native.clone())
        );
        browser.features.reverse();
        let common = negotiate(&native, Some(&browser));
        assert!(common.can_connect());
        assert!(common.permits(RELIABLE_UNORDERED_V1));
        assert!(common.permits("nd1.37"));
        assert!(common.permits("ndp.01abcdef2345"));
        assert!(!common.permits(TRANSPORT_ICE_QUIC_V1));
        assert!(negotiate(&native, Some(&native)).permits(TRANSPORT_ICE_QUIC_V1));

        let legacy = Announcement::local(&[]);
        assert!(!negotiate(&browser, None).can_connect());
        assert!(!negotiate(&legacy, Some(&browser)).can_connect());
        assert!(!negotiate(&browser, Some(&legacy)).can_connect());
        let explicit_three =
            PeerProtocols::new(Some(["nd1.3".into(), "ndp.01abcdef2345".into()])).announcement(&[]);
        assert!(!negotiate(&legacy, Some(&explicit_three)).can_connect());
        assert!(!negotiate(&explicit_three, Some(&legacy)).can_connect());
    }

    #[test]
    fn nd_rejects_mismatches_partial_invalid_conflicting_and_repeated_advertisements() {
        for features in [
            "nd1.7 ndp.01abcdef2345",
            "nd1.37 ndp.01abcdef2346",
            "nd1.37",
            "ndp.01abcdef2345",
            "nd1.0 ndp.01abcdef2345",
            "nd1.037 ndp.01abcdef2345",
            "nd1.4294967296 ndp.01abcdef2345",
            "nd1.+37 ndp.01abcdef2345",
            "ND1.37 ndp.01abcdef2345",
            "nd1.37 ndp.01ABCDEF2345",
            "nd1.37 ndp.01abcdef234",
            "nd1.37 ndp.01abcdef2345 nd2.37",
            "nd1.37 ndp.01abcdef2345 nd1.7",
            "nd1.37 ndp.01abcdef2345 nd1.37",
            "nd1.37 ndp.01abcdef2345 ndp.01abcdef2346",
            "nd1.37 ndp.01abcdef2345 ndp.01abcdef2345",
        ] {
            let mut tag = Announcement::local(&[]).tag();
            tag.extend(features.split_whitespace().map(str::to_owned));
            for peers in [nd_peers(), PeerProtocols::default()] {
                let local = peers.announcement(&[]);
                assert!(
                    !peers.observe("peer", &local, std::slice::from_ref(&tag)),
                    "{features}"
                );
                assert!(!peers.allows_identity("peer"));
                let tags = [nd_peers().announcement(&[]).tag(), local.tag()];
                assert!(!peers.observe("other", &local, &tags));
            }
        }
    }

    #[test]
    fn nd_requires_a_validated_identity_even_for_overlay_only_routes() {
        let mut table =
            DiscoveryTable::with_nd_features(Some(["nd1.37".into(), "ndp.01abcdef2345".into()]));
        let peers = table.protocols();
        let node = NodeId("node".into());
        assert!(!peers.decision(&node).unwrap().can_connect());
        assert!(!peers.allows_message_without_discovery("peer"));
        assert!(peers.incompatible_peers("room")[0]
            .reason
            .contains("missing"));
        let local = peers.announcement(&[]);
        assert!(peers.observe("peer", &local, &[local.tag()]));
        assert!(peers.allows_identity("peer"));
        assert!(!peers.decision(&node).unwrap().can_connect());
        table.bind_node(node.clone(), "peer".into(), u64::MAX);
        assert!(peers.decision(&node).unwrap().can_connect());
        assert!(peers.incompatible_peers("room").is_empty());
        table.sweep_expired(u64::MAX);
        assert!(peers.decision(&node).unwrap().can_connect());
        table.clear();
        assert!(!peers.decision(&node).unwrap().can_connect());
        assert!(!peers.allows_identity("peer"));
        assert_eq!(peers.announcement(&[]), local);
    }

    #[test]
    fn nd_preserves_wire_and_downgrade_diagnostics_before_checking_dimensions() {
        let peers = nd_peers();
        let local = peers.announcement(&[]);
        assert!(!peers.observe("peer", &local, &[remote(5, 6).tag()]));
        assert!(!peers.allows_message_without_discovery("peer"));
        assert!(peers.incompatible_peers("room")[0].reason.contains("5..6"));
        assert!(!peers.observe("peer", &local, &[local.tag()]));
        assert!(peers.incompatible_peers("room")[0]
            .reason
            .contains("downgrade"));
        assert!(peers.observe("fresh", &local, &[local.tag()]));
        assert!(!peers.observe("fresh", &local, &[]));
        assert!(!peers.allows_message_without_discovery("fresh"));
        assert!(peers
            .incompatible_peers("room")
            .iter()
            .all(|p| p.reason.contains("downgrade")));
    }

    #[test]
    fn highest_common_generation_and_only_shared_features() {
        let mut local = Announcement::local(&[TRANSPORT_ICE_QUIC_V1]);
        local.wire_generation = 6;
        let other = remote(5, 7);
        let expected = Decision::Compatible {
            generation: 6,
            features: vec!["ru1".into()],
        };
        assert_eq!(negotiate(&local, Some(&other)), expected);
        assert_eq!(negotiate(&other, Some(&local)), expected);
        let browser = Announcement::local(&[]);
        assert_eq!(browser.features, ["ru1"]);
        assert!(negotiate(&browser, Some(&remote(4, 6))).can_connect());
        assert!(!negotiate(&browser, Some(&local)).permits(TRANSPORT_ICE_QUIC_V1));
    }

    #[test]
    fn new_discovery_cannot_displace_nd_links_or_their_bindings() {
        let table = nd_peers();
        let announcement = table.announcement(&[]);
        let tags = [announcement.tag()];
        let nodes: Vec<_> = (0..MAX_TRACKED_IDENTITIES)
            .map(|i| NodeId(format!("peer-{i}")))
            .collect();
        for node in &nodes {
            assert!(table.observe(&node.0, &announcement, &tags));
            table.bind(node, &node.0);
        }
        table.protect_nd_links(&nodes);
        let next = NodeId("next".into());
        assert!(!table.observe(&next.0, &announcement, &tags));
        table.bind(&next, &next.0);
        assert!(nodes.iter().all(|id| table.admits_nd_node(id)));
        table.protect_nd_links(&nodes[1..]);
        assert!(table.observe(&next.0, &announcement, &tags));
        table.bind(&next, &next.0);
        assert!(table.admits_nd_node(&next));
        assert!(nodes[1..].iter().all(|id| table.admits_nd_node(id)));
        assert!(!table.admits_nd_node(&nodes[0]));
        let room = table.0.read().unwrap();
        assert_eq!(room.peers.len(), MAX_TRACKED_IDENTITIES);
        assert_eq!(room.bindings.len(), MAX_TRACKED_IDENTITIES);
    }

    #[test]
    fn tracked_identities_are_bounded() {
        let table = PeerProtocols::default();
        let local = Announcement::local(&[]);
        let tag = remote(4, 4).tag();
        for index in 0..MAX_TRACKED_IDENTITIES + 50 {
            let key = format!("key-{index}");
            assert!(table.observe(&key, &local, std::slice::from_ref(&tag)));
            table.bind(&NodeId(format!("node-{index}")), &key);
        }
        let room = table.0.read().unwrap();
        assert!(room.peers.len() <= MAX_TRACKED_IDENTITIES);
        assert!(room.bindings.len() <= MAX_TRACKED_IDENTITIES);
    }

    #[test]
    fn legacy_uses_existing_feature_checks_but_never_crosses_floor() {
        let local = Announcement::local(&[]);
        let legacy = negotiate(&local, None);
        assert_eq!(legacy, Decision::Legacy { generation: 4 });
        assert!(legacy.can_connect());
        assert!(legacy.permits(RELIABLE_UNORDERED_V1));
        assert!(!legacy.permits("future"));
        assert!(!negotiate(&remote(5, 6), None).can_connect());
        assert!(!negotiate(&remote(2, 5), Some(&remote(2, 3))).can_connect());
    }

    #[test]
    fn disjoint_ranges_explain_which_end_to_upgrade() {
        let local = Announcement::local(&[]);
        for (other, direction) in [
            (remote(5, 6), "Upgrade this build"),
            (remote(1, 3), "Upgrade the peer"),
        ] {
            let Decision::Incompatible { reason } = negotiate(&local, Some(&other)) else {
                panic!("disjoint ranges must fail");
            };
            let message = reason.to_string();
            assert!(message.contains(&local.to_string()));
            assert!(message.contains(&other.to_string()));
            assert!(message.contains(direction));
        }
    }

    #[test]
    fn invalid_tags_are_absent() {
        for raw in [
            "mistproto",
            "mistproto 4 4",
            "mistproto 0 0 1",
            "mistproto 4 5 1",
            "mistproto -1 4 1",
            "mistproto 4294967296 4 1",
            "mistproto 4 4 1 ru1 ru1",
            "mistproto 4 4 1 a b c d e",
            "mistproto 4 4 1 0123456789abcdef0",
            "mistproto 4 4 1 bad\n",
        ] {
            let tag = raw.split(' ').map(str::to_owned).collect();
            assert_eq!(Announcement::from_tags(&[tag]), None, "{raw:?}");
        }
        let mut tag = remote(4, 5).tag();
        assert_eq!(Announcement::from_tags(&[tag.clone(), tag.clone()]), None);
        tag[3] = "x".repeat(65);
        assert_eq!(Announcement::from_tags(&[tag]), None);
    }

    #[test]
    fn pins_survive_expiry_and_reject_either_lower_endpoint_or_removal() {
        let mut table = DiscoveryTable::default();
        let peers = table.protocols();
        let node = NodeId("node".into());
        let local = Announcement::local(&[]);
        let key = "original";
        assert!(peers.observe(key, &local, &[remote(4, 6).tag()]));
        table.bind_node(node.clone(), key.into(), u64::MAX);
        table.sweep_expired(u64::MAX);
        for tags in [
            vec![remote(4, 5).tag()],
            vec![remote(3, 7).tag()],
            vec![],
            vec![vec![TAG_PROTOCOL.into()]],
        ] {
            assert!(!peers.observe(key, &local, &tags));
            assert!(matches!(
                peers.decision(&node),
                Some(Decision::Incompatible {
                    reason: IncompatibilityReason::Downgrade { .. }
                })
            ));
        }
        assert_eq!(peers.incompatible_peers("room").len(), 1);
        assert!(peers.observe("fresh", &local, &[]));
        table.bind_node(node.clone(), "fresh".into(), u64::MAX);
        assert!(peers.decision(&node).is_none());
        assert!(!peers.allows_identity(key));
        table.clear();
        assert!(peers.observe(key, &local, &[]));
    }

    #[test]
    fn incompatible_identity_cannot_revert_to_legacy_or_a_lower_supported_range() {
        let peers = PeerProtocols::default();
        let local = Announcement::local(&[]);
        assert!(!peers.observe("key", &local, &[remote(5, 6).tag()]));
        let info = diagnostics(&[], peers.incompatible_peers("room"));
        assert_eq!(info["libraryVersion"], LIBRARY_VERSION);
        assert_eq!(info["wireGeneration"], 4);
        assert_eq!(info["minWireGeneration"], 4);
        assert_eq!(info["storageFormatGeneration"], 1);
        assert_eq!(info["features"], serde_json::json!(["ru1"]));
        let peer = &info["incompatiblePeers"][0];
        assert_eq!(peer["roomId"], "room");
        assert_eq!(peer["signalingPubkey"], "key");
        assert!(peer["reason"].as_str().unwrap().contains("5..6"));
        assert!(!peers.observe("key", &local, &[]));
        assert!(!peers.observe("key", &local, &[local.tag()]));
        assert!(peers.observe("replacement", &local, &[local.tag()]));
    }
}
