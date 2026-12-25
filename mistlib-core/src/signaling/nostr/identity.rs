use super::signature::{generate_secret_key_bytes, xonly_public_key_hex};
use super::util::{hex_encode, now_unix_seconds};
use crate::error::{MistError, Result};
use crate::node_identity::{signaling_key_statement, NodeIdentity, NodeProof};
use crate::types::NodeId;
use std::collections::HashMap;
use std::fmt;

#[derive(Clone, PartialEq, Eq)]
pub struct SignalingSecretKey([u8; 32]);

impl SignalingSecretKey {
    pub fn generate() -> Self {
        Self(generate_secret_key_bytes())
    }

    pub fn from_bytes_for_tests(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for SignalingSecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SignalingSecretKey(<redacted>)")
    }
}

#[derive(Clone)]
pub struct TemporarySignalingIdentity {
    pub public_key: String,
    secret_key: SignalingSecretKey,
    /// The node key's statement that `public_key` speaks for this node. Sent
    /// with every message.
    node_proof: Option<NodeProof>,
}

impl TemporarySignalingIdentity {
    pub fn generate() -> Self {
        Self::from_secret_key(SignalingSecretKey::generate())
    }

    pub fn from_secret_key(secret_key: SignalingSecretKey) -> Self {
        let public_key = xonly_public_key_hex(secret_key.as_bytes())
            .expect("SignalingSecretKey must be a valid secp256k1 secret key");
        Self {
            public_key,
            secret_key,
            node_proof: None,
        }
    }

    /// Has the node key vouch for this signaling key. Without a node key the
    /// identity stays as it is.
    pub async fn vouched_by(mut self, node: Option<&NodeIdentity>) -> Result<Self> {
        if let Some(node) = node {
            let statement = signaling_key_statement(&node.node_id(), &self.public_key);
            self.node_proof = Some(node.prove(&statement).await?);
        }
        Ok(self)
    }

    #[cfg(test)]
    pub(crate) fn with_node_proof_for_tests(mut self, proof: Option<NodeProof>) -> Self {
        self.node_proof = proof;
        self
    }

    pub fn node_proof(&self) -> Option<&NodeProof> {
        self.node_proof.as_ref()
    }

    pub fn secret_key(&self) -> &SignalingSecretKey {
        &self.secret_key
    }

    pub fn short_public_key(&self) -> String {
        hex_encode(&self.public_key.as_bytes()[..8.min(self.public_key.len())])
    }
}

impl fmt::Debug for TemporarySignalingIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TemporarySignalingIdentity")
            .field("public_key", &self.public_key)
            .field("secret_key", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryEntry {
    pub signaling_pubkey: String,
    pub expires_at: u64,
    pub topology_rank: String,
}

/// A node id's binding to a signaling pubkey, plus the peer-declared session
/// epoch (typically the `joined_at` timestamp carried on discovery/message
/// envelopes) that binding was last seen with. `epoch` is `None` when the
/// peer never supplied one (e.g. a legacy sender, or the binding was created
/// via one of the epoch-agnostic `bind_node*` wrappers).
#[derive(Clone, Debug, PartialEq, Eq)]
struct NodeBinding {
    pubkey: String,
    epoch: Option<u64>,
}

/// Outcome of binding a node id to a signaling pubkey.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindOutcome {
    /// Already bound to this same pubkey.
    Known,
    /// First time this node id is bound.
    New,
    /// The node id was bound to a *different* pubkey and the change was
    /// accepted: the peer restarted (browser reload) with a fresh signaling
    /// identity under the same node id.
    Rebound { previous_pubkey: String },
}

impl BindOutcome {
    /// True only for [`BindOutcome::Known`].
    pub fn is_known(&self) -> bool {
        matches!(self, BindOutcome::Known)
    }

    /// The pubkey this node id was bound to before the rebind, if this
    /// outcome is a [`BindOutcome::Rebound`].
    pub fn rebound_from(&self) -> Option<&str> {
        match self {
            BindOutcome::Rebound { previous_pubkey } => Some(previous_pubkey.as_str()),
            _ => None,
        }
    }
}

fn newer_epoch(stored: Option<u64>, incoming: Option<u64>) -> Option<u64> {
    match (stored, incoming) {
        (Some(stored), Some(incoming)) => Some(stored.max(incoming)),
        (Some(stored), None) => Some(stored),
        (None, Some(incoming)) => Some(incoming),
        (None, None) => None,
    }
}

#[derive(Default, Debug)]
pub struct DiscoveryTable {
    protocols: std::sync::Arc<crate::protocol::PeerProtocols>,
    by_pubkey: HashMap<String, DiscoveryEntry>,
    node_to_pubkey: HashMap<NodeId, NodeBinding>,
    superseded: HashMap<String, u64>,
    binding_stamps: HashMap<NodeId, (u64, u64)>,
    /// Pubkeys of nodes whose connection to us ended, with the entry's expiry
    /// at that moment. They stay bound (a reconnect still works) but stop
    /// counting as discovery responders: a node that restarts several times
    /// under new identities (Unity Play Mode, browser reloads) would otherwise
    /// fill the responder slots with identities that left, and no live member
    /// would answer its next discovery until those entries expire.
    departed: HashMap<String, u64>,
}

impl DiscoveryTable {
    pub fn with_nd_features(features: Option<[String; 2]>) -> Self {
        Self {
            protocols: std::sync::Arc::new(crate::protocol::PeerProtocols::new(features)),
            ..Self::default()
        }
    }

    pub fn protocols(&self) -> std::sync::Arc<crate::protocol::PeerProtocols> {
        self.protocols.clone()
    }

    /// Check the sender again under the table lock immediately before binding
    /// its NodeId. Only a verified and replay-checked Request may supply a
    /// discovery here. A bare signaling message cannot establish an ND pin.
    pub fn admit_message_protocol(
        &self,
        key: &str,
        transports: &[&str],
        discovery: Option<&super::event::NostrEvent>,
    ) -> bool {
        match discovery {
            Some(event) => {
                !self.is_superseded(key)
                    && event.pubkey == key
                    && self.protocols.observe(
                        key,
                        &self.protocols.announcement(transports),
                        &event.tags,
                    )
            }
            None => self.protocols.allows_identity(key),
        }
    }

    pub fn insert_pubkey(&mut self, signaling_pubkey: String, expires_at: u64) {
        let topology_rank = signaling_pubkey.clone();
        self.insert_pubkey_with_rank(signaling_pubkey, expires_at, topology_rank);
    }

    pub fn insert_pubkey_with_rank(
        &mut self,
        signaling_pubkey: String,
        expires_at: u64,
        topology_rank: String,
    ) {
        self.insert_pubkey_with_rank_at(
            signaling_pubkey,
            expires_at,
            topology_rank,
            now_unix_seconds(),
        );
    }

    fn insert_pubkey_with_rank_at(
        &mut self,
        signaling_pubkey: String,
        expires_at: u64,
        topology_rank: String,
        now: u64,
    ) {
        self.sweep_expired(now);
        if self.is_superseded(&signaling_pubkey) {
            return;
        }
        // A newer discovery shows the identity is alive again.
        if self
            .departed
            .get(&signaling_pubkey)
            .is_some_and(|marked| expires_at > *marked)
        {
            self.departed.remove(&signaling_pubkey);
        }
        let expires_at = self
            .by_pubkey
            .get(&signaling_pubkey)
            .map_or(expires_at, |entry| entry.expires_at.max(expires_at));
        self.by_pubkey.insert(
            signaling_pubkey.clone(),
            DiscoveryEntry {
                signaling_pubkey,
                expires_at,
                topology_rank,
            },
        );
    }

    pub fn bind_node(&mut self, node_id: NodeId, signaling_pubkey: String, expires_at: u64) {
        let _ = self.bind_node_checked(node_id, signaling_pubkey, expires_at);
    }

    pub fn bind_node_checked(
        &mut self,
        node_id: NodeId,
        signaling_pubkey: String,
        expires_at: u64,
    ) -> Result<bool> {
        let topology_rank = signaling_pubkey.clone();
        self.bind_node_checked_with_rank(node_id, signaling_pubkey, expires_at, topology_rank)
    }

    pub fn bind_node_checked_with_rank(
        &mut self,
        node_id: NodeId,
        signaling_pubkey: String,
        expires_at: u64,
        topology_rank: String,
    ) -> Result<bool> {
        self.bind_node_checked_with_rank_and_rebind(
            node_id,
            signaling_pubkey,
            expires_at,
            topology_rank,
            false,
        )
    }

    /// Thin wrapper over [`bind_node_with_epoch`](Self::bind_node_with_epoch)
    /// that never supplies a session epoch. Kept byte-for-byte identical in
    /// behavior to its pre-epoch implementation for existing callers
    /// (mistlib-native, mistlib-wasm): with `sender_epoch: None`, a pubkey
    /// change is only ever accepted when `allow_rebind` is true, exactly as
    /// before.
    pub fn bind_node_checked_with_rank_and_rebind(
        &mut self,
        node_id: NodeId,
        signaling_pubkey: String,
        expires_at: u64,
        topology_rank: String,
        allow_rebind: bool,
    ) -> Result<bool> {
        self.bind_node_with_epoch(
            node_id,
            signaling_pubkey,
            expires_at,
            topology_rank,
            None,
            allow_rebind,
        )
        .map(|outcome| outcome.is_known())
    }

    /// Binds `node_id` to `signaling_pubkey`, taking a peer-declared session
    /// epoch (`sender_epoch`, the `joined_at` timestamp carried on a
    /// discovery/message envelope) into account when the node id is already
    /// bound to a *different* pubkey.
    ///
    /// If the node id is unbound, the binding is created (`New`). If it is
    /// already bound to the same pubkey, the stored epoch is advanced to the
    /// newer of the stored and incoming epoch (`Known`). If it is bound to a
    /// *different* pubkey, the rebind is accepted (`Rebound`) when either:
    ///   a. `sender_epoch` is strictly greater than the stored epoch (or the
    ///      stored epoch is absent) — a genuinely newer session announcing
    ///      itself, e.g. a browser peer that reloaded and regenerated its
    ///      temporary signaling keypair while keeping the same host-assigned
    ///      `NodeId`; or
    ///   b. `allow_rebind` is set, preserving the pre-epoch escape hatch.
    /// Otherwise the pubkey change is rejected with the pre-existing
    /// `"Nostr sender node id changed pubkey"` error.
    ///
    /// Security note: path (a) intentionally trusts a peer-declared,
    /// unauthenticated `joined_at` value — a hostile room member could send
    /// a large `joined_at` to steal an existing node id's binding away from
    /// its legitimate owner. This is an accepted trade-off, not an
    /// oversight: the pre-existing guard was already weak (any member can
    /// freely claim an *unbound* node id, and only the "already bound to a
    /// different pubkey" case was ever guarded), and dropping every message
    /// from a validly-reloaded peer for the full discovery TTL (minutes) is
    /// a hard availability failure in exchange for a marginal hardening of
    /// an already-soft guard. Epochs must be STRICTLY greater than the
    /// stored value to win a rebind; a tie is rejected (unless
    /// `allow_rebind` is set), so a replayed/duplicate `joined_at` cannot
    /// steal a binding.
    ///
    /// Key-bound node ids (`NodeId::is_key_bound`) do not have this weakness:
    /// `decode_message_event` refuses their messages unless the node key vouches
    /// for the sending pubkey, so only the same key ever gets here.
    pub fn bind_node_with_epoch(
        &mut self,
        node_id: NodeId,
        signaling_pubkey: String,
        expires_at: u64,
        topology_rank: String,
        sender_epoch: Option<u64>,
        allow_rebind: bool,
    ) -> Result<BindOutcome> {
        self.bind_node_with_epoch_at(
            node_id,
            signaling_pubkey,
            expires_at,
            topology_rank,
            sender_epoch,
            allow_rebind,
            now_unix_seconds(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_node_with_epoch_at(
        &mut self,
        node_id: NodeId,
        signaling_pubkey: String,
        expires_at: u64,
        topology_rank: String,
        sender_epoch: Option<u64>,
        allow_rebind: bool,
        now: u64,
    ) -> Result<BindOutcome> {
        self.sweep_expired(now);

        if self.is_superseded(&signaling_pubkey) {
            return Err(MistError::Signaling("Nostr superseded pubkey".into()));
        }
        let (outcome, epoch) = match self.node_to_pubkey.get(&node_id) {
            None => (BindOutcome::New, sender_epoch),
            Some(existing) if existing.pubkey == signaling_pubkey => (
                BindOutcome::Known,
                newer_epoch(existing.epoch, sender_epoch),
            ),
            Some(existing) => {
                let previous_pubkey = existing.pubkey.clone();
                let stored_epoch = existing.epoch;
                let epoch_is_newer = matches!(
                    sender_epoch,
                    Some(candidate) if stored_epoch.is_none_or(|stored| candidate > stored)
                );
                if epoch_is_newer || allow_rebind {
                    let until = self
                        .by_pubkey
                        .get(&previous_pubkey)
                        .map_or(expires_at, |e| e.expires_at.max(expires_at));
                    self.superseded.insert(previous_pubkey.clone(), until);
                    tracing::info!(
                        "[DiscoveryRetired] action=retire pubkey={} replacement={}",
                        previous_pubkey,
                        signaling_pubkey
                    );
                    self.by_pubkey.remove(&previous_pubkey);
                    (BindOutcome::Rebound { previous_pubkey }, sender_epoch)
                } else {
                    return Err(MistError::Signaling(
                        "Nostr sender node id changed pubkey".to_string(),
                    ));
                }
            }
        };

        self.insert_pubkey_with_rank_at(signaling_pubkey.clone(), expires_at, topology_rank, now);
        if !outcome.is_known() || self.protocols.requires_nd() {
            self.protocols.bind(&node_id, &signaling_pubkey);
        }
        self.node_to_pubkey.insert(
            node_id,
            NodeBinding {
                pubkey: signaling_pubkey,
                epoch,
            },
        );
        Ok(outcome)
    }

    /// Existing 0.7 events already carry these clocks; no wire extension.
    /// Anonymous discovery cannot identify a node until its first Request.
    #[allow(clippy::too_many_arguments)]
    pub fn bind_node_with_stamp(
        &mut self,
        node: NodeId,
        pubkey: String,
        expires: u64,
        rank: String,
        joined: Option<u64>,
        created: u64,
        allow_legacy_rebind: bool,
        now: u64,
    ) -> Result<BindOutcome> {
        self.sweep_expired(now);
        let stamp = (joined.unwrap_or(0), created);
        if self.is_superseded(&pubkey)
            || (!allow_legacy_rebind
                && self.binding_stamps.get(&node).is_some_and(|old| {
                    self.node_to_pubkey
                        .get(&node)
                        .is_some_and(|b| b.pubkey != pubkey)
                        && stamp <= *old
                }))
        {
            tracing::debug!(
                "[DiscoveryRetired] action=drop reason=older_binding pubkey={}",
                pubkey
            );
            return Err(MistError::Signaling("Nostr stale binding".into()));
        }
        let tie_newer = self
            .binding_stamps
            .get(&node)
            .is_some_and(|old| stamp > *old);
        let outcome = self.bind_node_with_epoch_at(
            node.clone(),
            pubkey,
            expires,
            rank,
            joined,
            tie_newer || allow_legacy_rebind,
            now,
        )?;
        self.binding_stamps
            .entry(node)
            .and_modify(|old| *old = (*old).max(stamp))
            .or_insert(stamp);
        Ok(outcome)
    }

    pub fn retry_token(&mut self, node: &NodeId) -> Option<String> {
        let pubkey = self.pubkey_for_node(node)?;
        if !self.protocols.allows_identity(&pubkey) {
            return None;
        }
        Some(format!(
            "{}:{:?}:{:?}",
            pubkey,
            self.binding_stamps.get(node),
            self.expires_at_for_pubkey(&pubkey)
        ))
    }

    pub fn bindings(&mut self) -> Vec<(NodeId, String)> {
        self.sweep_expired(now_unix_seconds());
        self.node_to_pubkey
            .iter()
            .map(|(node, b)| (node.clone(), b.pubkey.clone()))
            .collect()
    }

    /// Live identities whose node id is still unknown, newest first.
    pub fn unbound_pubkeys(&mut self) -> Vec<String> {
        self.sweep_expired(now_unix_seconds());
        let bound: std::collections::HashSet<_> =
            self.node_to_pubkey.values().map(|b| &b.pubkey).collect();
        let mut keys: Vec<_> = self
            .by_pubkey
            .iter()
            .filter(|(key, _)| {
                !bound.contains(key)
                    && !self.superseded.contains_key(*key)
                    && self.protocols.allows_identity(key)
            })
            .map(|(key, entry)| (std::cmp::Reverse(entry.expires_at), key.clone()))
            .collect();
        keys.sort();
        keys.into_iter().map(|(_, key)| key).collect()
    }

    /// Empty preferences preserve ordinary relay key resolution. With ND
    /// introductions, only locally verified, live, unbound identities may be
    /// queried. Reject an ambiguous short tag rather than guessing a key.
    pub fn resolution_keys(&mut self, preferred: &[u64]) -> Vec<String> {
        let keys = self.unbound_pubkeys();
        if preferred.is_empty() {
            return keys;
        }
        let mut matches = HashMap::new();
        for key in keys {
            if let Some(tag) = self.protocols.nd_lookup_tag(&key) {
                matches
                    .entry(tag)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(key));
            }
        }
        preferred
            .iter()
            .filter_map(|tag| matches.remove(tag).flatten())
            .collect()
    }

    pub fn is_superseded(&self, pubkey: &str) -> bool {
        self.superseded.contains_key(pubkey)
    }

    pub fn pubkey_for_node(&mut self, node_id: &NodeId) -> Option<String> {
        self.sweep_expired(now_unix_seconds());
        self.node_to_pubkey
            .get(node_id)
            .map(|binding| binding.pubkey.clone())
    }

    /// The session epoch (peer-declared `joined_at`) last recorded for
    /// `node_id`'s current binding, if any. `None` both when the node id is
    /// unbound and when it is bound but no epoch has ever been supplied for
    /// it.
    pub fn epoch_for_node(&self, node_id: &NodeId) -> Option<u64> {
        self.node_to_pubkey
            .get(node_id)
            .and_then(|binding| binding.epoch)
    }

    /// Removes `node_id`'s binding and its backing `by_pubkey` entry,
    /// returning the pubkey it was bound to.
    pub fn unbind_node(&mut self, node_id: &NodeId) -> Option<String> {
        let binding = self.node_to_pubkey.remove(node_id)?;
        self.by_pubkey.remove(&binding.pubkey);
        Some(binding.pubkey)
    }

    /// Renews the discovery entry backing an already-bound node using the
    /// receiver's own clock (`now + ttl_seconds`), without altering the
    /// pubkey binding itself.
    ///
    /// Discovery-table entries otherwise only get their `expires_at` pushed
    /// forward by periodic discovery re-announcements (every ~ttl/2). If a
    /// single re-announcement is missed (e.g. during relay reconnect churn),
    /// a peer we are actively exchanging signaling messages with can still
    /// lapse out of `node_to_pubkey` and start failing with `RouteNotFound`.
    /// Call this whenever a signaling message from `node_id` has just been
    /// validated and accepted, so an active peer's entry cannot expire out
    /// from under an in-progress exchange (e.g. an ICE-restart negotiation).
    ///
    /// No-ops if `node_id` is not currently bound to a pubkey; this never
    /// creates a binding and never changes which pubkey a node is bound to,
    /// so it does not weaken the pubkey-change rejection guard in
    /// `bind_node_checked_with_rank_and_rebind`.
    pub fn touch_node(&mut self, node_id: &NodeId, ttl_seconds: u64) {
        let now = now_unix_seconds();
        self.sweep_expired(now);
        let Some(pubkey) = self
            .node_to_pubkey
            .get(node_id)
            .map(|binding| binding.pubkey.clone())
        else {
            return;
        };
        self.departed.remove(&pubkey);
        if let Some(entry) = self.by_pubkey.get_mut(&pubkey) {
            entry.expires_at = entry.expires_at.max(now.saturating_add(ttl_seconds));
        }
    }

    /// The connection to `node_id` ended. Its identity keeps its binding but
    /// no longer takes a discovery responder slot until it shows new signs of
    /// life (a newer discovery or `touch_node`). Unbound nodes are ignored.
    pub fn mark_node_departed(&mut self, node_id: &NodeId) {
        self.sweep_expired(now_unix_seconds());
        let Some(pubkey) = self
            .node_to_pubkey
            .get(node_id)
            .map(|binding| binding.pubkey.clone())
        else {
            return;
        };
        if let Some(entry) = self.by_pubkey.get(&pubkey) {
            self.departed.insert(pubkey, entry.expires_at);
        }
    }

    pub fn is_departed(&self, pubkey: &str) -> bool {
        self.departed.contains_key(pubkey)
    }

    pub fn active_pubkeys(&mut self) -> Vec<String> {
        self.sweep_expired(now_unix_seconds());
        self.by_pubkey.keys().cloned().collect()
    }

    pub fn responder_pubkeys_for(
        &mut self,
        subject_pubkey: &str,
        subject_rank: &str,
        local_pubkey: &str,
        local_rank: &str,
        limit: usize,
    ) -> Vec<String> {
        self.sweep_expired(now_unix_seconds());
        if limit == 0 {
            return Vec::new();
        }

        let mut ranked: Vec<(String, String)> = self
            .by_pubkey
            .values()
            .filter(|entry| {
                !self.departed.contains_key(&entry.signaling_pubkey)
                    && self.protocols.allows_identity(&entry.signaling_pubkey)
            })
            .map(|entry| (entry.topology_rank.clone(), entry.signaling_pubkey.clone()))
            .collect();

        if !ranked.iter().any(|(_, pubkey)| pubkey == local_pubkey) {
            ranked.push((local_rank.to_string(), local_pubkey.to_string()));
        }
        if !ranked.iter().any(|(_, pubkey)| pubkey == subject_pubkey) {
            ranked.push((subject_rank.to_string(), subject_pubkey.to_string()));
        }

        ranked.sort();
        ranked.dedup_by(|left, right| left.1 == right.1);
        if ranked.len() <= 1 {
            return Vec::new();
        }

        let Some(subject_index) = ranked
            .iter()
            .position(|(_, pubkey)| pubkey == subject_pubkey)
        else {
            return Vec::new();
        };

        let mut responders = Vec::with_capacity(limit.min(ranked.len()));
        for offset in 1..ranked.len() {
            let index = (subject_index + ranked.len() - offset) % ranked.len();
            let pubkey = &ranked[index].1;
            if pubkey == subject_pubkey {
                continue;
            }
            responders.push(pubkey.clone());
            if responders.len() == limit {
                break;
            }
        }
        responders
    }

    pub fn expires_at_for_pubkey(&self, signaling_pubkey: &str) -> Option<u64> {
        self.by_pubkey
            .get(signaling_pubkey)
            .map(|entry| entry.expires_at)
    }

    pub fn sweep_expired(&mut self, now: u64) {
        self.superseded.retain(|_, expires| *expires > now);
        self.by_pubkey.retain(|_, entry| entry.expires_at > now);
        self.node_to_pubkey
            .retain(|_, binding| self.by_pubkey.contains_key(&binding.pubkey));
        self.binding_stamps
            .retain(|node, _| self.node_to_pubkey.contains_key(node));
        self.departed
            .retain(|pubkey, _| self.by_pubkey.contains_key(pubkey));
    }

    pub fn clear(&mut self) {
        self.protocols.clear();
        self.by_pubkey.clear();
        self.node_to_pubkey.clear();
        self.superseded.clear();
        self.binding_stamps.clear();
        self.departed.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{now_unix_seconds, BindOutcome, DiscoveryTable};
    use crate::types::NodeId;
    use std::time::Duration;

    /// Two identities that left sit between the newcomer and the only live
    /// member in rank order, so with two responder slots nobody live answers.
    fn table_with_departed_neighbors(expires: u64) -> DiscoveryTable {
        let mut table = DiscoveryTable::default();
        for (node, pubkey, rank) in [("old-1", "pk-old-1", "b"), ("old-2", "pk-old-2", "c")] {
            table
                .bind_node_checked_with_rank(
                    NodeId(node.into()),
                    pubkey.into(),
                    expires,
                    rank.into(),
                )
                .unwrap();
        }
        table
    }

    #[test]
    fn departed_identities_do_not_take_discovery_responder_slots() {
        let expires = now_unix_seconds() + 600;
        let mut table = table_with_departed_neighbors(expires);
        let responders = table.responder_pubkeys_for("pk-new", "d", "pk-live", "a", 2);
        assert!(!responders.contains(&"pk-live".to_string()));

        table.mark_node_departed(&NodeId("old-1".into()));
        table.mark_node_departed(&NodeId("old-2".into()));
        let responders = table.responder_pubkeys_for("pk-new", "d", "pk-live", "a", 2);
        assert_eq!(responders, vec!["pk-live".to_string()]);
        // The binding stays, so the departed node can still reconnect.
        assert_eq!(
            table.pubkey_for_node(&NodeId("old-1".into())),
            Some("pk-old-1".to_string())
        );
    }

    #[test]
    fn departed_identity_counts_again_after_new_signs_of_life() {
        let expires = now_unix_seconds() + 600;
        let mut table = table_with_departed_neighbors(expires);
        table.mark_node_departed(&NodeId("old-1".into()));
        table.mark_node_departed(&NodeId("old-2".into()));

        // A replay of the same discovery does not revive it; a refresh does.
        table.insert_pubkey_with_rank("pk-old-1".into(), expires, "b".into());
        assert!(table.is_departed("pk-old-1"));
        table.insert_pubkey_with_rank("pk-old-1".into(), expires + 300, "b".into());
        assert!(!table.is_departed("pk-old-1"));
        // Live traffic from the node also revives it.
        table.touch_node(&NodeId("old-2".into()), 600);
        assert!(!table.is_departed("pk-old-2"));

        let responders = table.responder_pubkeys_for("pk-new", "d", "pk-live", "a", 2);
        assert_eq!(
            responders,
            vec!["pk-old-2".to_string(), "pk-old-1".to_string()]
        );
    }

    #[test]
    fn marking_an_unbound_node_departed_is_a_noop() {
        let mut table = DiscoveryTable::default();
        table.insert_pubkey("pk-anon".into(), now_unix_seconds() + 600);
        table.mark_node_departed(&NodeId("unknown".into()));
        assert!(!table.is_departed("pk-anon"));
    }

    #[test]
    fn touch_node_renews_entry_past_its_original_expiry() {
        let mut table = DiscoveryTable::default();
        let node = NodeId("peer-active".to_string());
        let near_expiry = now_unix_seconds() + 1;
        table.bind_node(node.clone(), "pk-active".to_string(), near_expiry);
        assert_eq!(table.pubkey_for_node(&node), Some("pk-active".to_string()));

        // A live signaling message from this peer is processed; renew it
        // well past the (soon to lapse) original expiry.
        table.touch_node(&node, 5);

        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(
            table.pubkey_for_node(&node),
            Some("pk-active".to_string()),
            "touched entry must survive past its original expires_at"
        );
    }

    #[test]
    fn touch_node_is_a_noop_for_unbound_node() {
        let mut table = DiscoveryTable::default();
        let unbound = NodeId("stranger".to_string());
        // Should not panic and should not create a binding.
        table.touch_node(&unbound, 600);
        assert_eq!(table.pubkey_for_node(&unbound), None);
    }

    #[test]
    fn silent_peer_entry_still_expires_without_touch() {
        let mut table = DiscoveryTable::default();
        let node = NodeId("peer-silent".to_string());
        let near_expiry = now_unix_seconds() + 1;
        table.bind_node(node.clone(), "pk-silent".to_string(), near_expiry);
        assert_eq!(table.pubkey_for_node(&node), Some("pk-silent".to_string()));

        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(
            table.pubkey_for_node(&node),
            None,
            "an un-touched entry should still expire as before"
        );
    }

    #[test]
    fn responder_pubkeys_use_predecessors_on_rank_ring() {
        let mut table = DiscoveryTable::default();
        table.insert_pubkey_with_rank("a".to_string(), u64::MAX, "01".to_string());
        table.insert_pubkey_with_rank("b".to_string(), u64::MAX, "02".to_string());
        table.insert_pubkey_with_rank("c".to_string(), u64::MAX, "03".to_string());

        let responders = table.responder_pubkeys_for("d", "04", "c", "03", 2);
        assert_eq!(responders, vec!["c".to_string(), "b".to_string()]);
    }

    #[test]
    fn unlimited_responders_include_every_other_peer() {
        let mut table = DiscoveryTable::default();
        for key in ["a", "b"] {
            table.insert_pubkey_with_rank(key.into(), u64::MAX, key.into());
        }
        let responders = table.responder_pubkeys_for("d", "d", "c", "c", usize::MAX);
        assert_eq!(responders, vec!["c", "b", "a"]);
    }

    #[test]
    fn responder_pubkeys_wrap_for_lowest_rank_subject() {
        let mut table = DiscoveryTable::default();
        table.insert_pubkey_with_rank("a".to_string(), u64::MAX, "01".to_string());
        table.insert_pubkey_with_rank("b".to_string(), u64::MAX, "02".to_string());
        table.insert_pubkey_with_rank("c".to_string(), u64::MAX, "03".to_string());

        let responders = table.responder_pubkeys_for("z", "00", "c", "03", 2);
        assert_eq!(responders, vec!["c".to_string(), "b".to_string()]);
    }

    #[test]
    fn newer_epoch_wins_rebind_even_without_allow_rebind() {
        let mut table = DiscoveryTable::default();
        let node = NodeId("peer-reload".to_string());
        let far_future = now_unix_seconds() + 3600;

        table
            .bind_node_with_epoch(
                node.clone(),
                "pk-old".to_string(),
                far_future,
                "rank".to_string(),
                Some(100),
                false,
            )
            .unwrap();

        let outcome = table
            .bind_node_with_epoch(
                node.clone(),
                "pk-new".to_string(),
                far_future,
                "rank".to_string(),
                Some(200),
                false,
            )
            .unwrap();

        assert_eq!(
            outcome,
            BindOutcome::Rebound {
                previous_pubkey: "pk-old".to_string()
            }
        );
        assert_eq!(table.pubkey_for_node(&node), Some("pk-new".to_string()));
        assert!(!table.active_pubkeys().contains(&"pk-old".to_string()));
    }

    #[test]
    fn equal_epoch_is_rejected_without_allow_rebind() {
        let mut table = DiscoveryTable::default();
        let node = NodeId("peer-reload".to_string());
        let far_future = now_unix_seconds() + 3600;

        table
            .bind_node_with_epoch(
                node.clone(),
                "pk-old".to_string(),
                far_future,
                "rank".to_string(),
                Some(100),
                false,
            )
            .unwrap();

        let result = table.bind_node_with_epoch(
            node,
            "pk-new".to_string(),
            far_future,
            "rank".to_string(),
            Some(100),
            false,
        );
        assert!(result.is_err());
    }

    #[test]
    fn older_epoch_is_rejected_without_allow_rebind() {
        let mut table = DiscoveryTable::default();
        let node = NodeId("peer-reload".to_string());
        let far_future = now_unix_seconds() + 3600;

        table
            .bind_node_with_epoch(
                node.clone(),
                "pk-old".to_string(),
                far_future,
                "rank".to_string(),
                Some(100),
                false,
            )
            .unwrap();

        let result = table.bind_node_with_epoch(
            node,
            "pk-new".to_string(),
            far_future,
            "rank".to_string(),
            Some(50),
            false,
        );
        assert!(result.is_err());
    }

    #[test]
    fn missing_sender_epoch_is_rejected_without_allow_rebind() {
        // Regression guard: a legacy peer that never supplies a `joined_at`
        // must keep hitting the old strict rejection, not slip through.
        let mut table = DiscoveryTable::default();
        let node = NodeId("peer-legacy".to_string());
        let far_future = now_unix_seconds() + 3600;

        table
            .bind_node_with_epoch(
                node.clone(),
                "pk-old".to_string(),
                far_future,
                "rank".to_string(),
                Some(100),
                false,
            )
            .unwrap();

        let result = table.bind_node_with_epoch(
            node,
            "pk-new".to_string(),
            far_future,
            "rank".to_string(),
            None,
            false,
        );
        assert!(result.is_err());
    }

    #[test]
    fn unset_stored_epoch_allows_a_later_epoch_to_rebind() {
        // A peer that upgraded mid-session (bound without an epoch, e.g. via
        // a plain `bind_node`) must not be permanently locked out just
        // because its original binding predates epoch support.
        let mut table = DiscoveryTable::default();
        let node = NodeId("peer-upgraded".to_string());
        let far_future = now_unix_seconds() + 3600;

        table.bind_node(node.clone(), "pk-old".to_string(), far_future);
        assert_eq!(table.epoch_for_node(&node), None);

        let outcome = table
            .bind_node_with_epoch(
                node.clone(),
                "pk-new".to_string(),
                far_future,
                "rank".to_string(),
                Some(1),
                false,
            )
            .unwrap();

        assert_eq!(
            outcome,
            BindOutcome::Rebound {
                previous_pubkey: "pk-old".to_string()
            }
        );
        assert_eq!(table.pubkey_for_node(&node), Some("pk-new".to_string()));
    }

    #[test]
    fn same_pubkey_with_increasing_epochs_stays_known_and_tracks_newest() {
        let mut table = DiscoveryTable::default();
        let node = NodeId("peer-steady".to_string());
        let far_future = now_unix_seconds() + 3600;

        let first = table
            .bind_node_with_epoch(
                node.clone(),
                "pk-steady".to_string(),
                far_future,
                "rank".to_string(),
                Some(10),
                false,
            )
            .unwrap();
        assert_eq!(first, BindOutcome::New);

        let second = table
            .bind_node_with_epoch(
                node.clone(),
                "pk-steady".to_string(),
                far_future,
                "rank".to_string(),
                Some(20),
                false,
            )
            .unwrap();
        assert_eq!(second, BindOutcome::Known);
        assert_eq!(table.epoch_for_node(&node), Some(20));
    }

    #[test]
    fn unbind_node_removes_binding_and_pubkey_entry() {
        let mut table = DiscoveryTable::default();
        let node = NodeId("peer-leaving".to_string());
        let far_future = now_unix_seconds() + 3600;
        table.bind_node(node.clone(), "pk-leaving".to_string(), far_future);

        let removed = table.unbind_node(&node);
        assert_eq!(removed, Some("pk-leaving".to_string()));
        assert_eq!(table.pubkey_for_node(&node), None);
        assert!(!table.active_pubkeys().contains(&"pk-leaving".to_string()));
    }
}

#[cfg(test)]
mod courtesy_tests {
    use super::*;
    #[test]
    fn nd_lookups_only_order_unbound_verified_advertisements_and_never_bind() {
        let mut table =
            DiscoveryTable::with_nd_features(Some(["nd1.7".into(), "ndp.123456abcdef".into()]));
        let now = now_unix_seconds();
        let protocols = table.protocols();
        let announcement = protocols.announcement(&[]);
        let tags = [announcement.tag()];
        for (i, key) in ["near", "other", "far", "bound", "expired"]
            .iter()
            .enumerate()
        {
            assert!(protocols.observe(key, &announcement, &tags));
            let deadline = if *key == "expired" {
                now - 1
            } else {
                now + 100 + i as u64
            };
            table.insert_pubkey(key.to_string(), deadline);
        }
        table.bind_node(NodeId("verified".into()), "bound".into(), now + 110);
        table.insert_pubkey("unsigned".into(), now + 500);
        assert!(!protocols.observe("rejected", &announcement, &[]));
        table.insert_pubkey("rejected".into(), now + 501);
        let labels = [
            "unsigned", "expired", "bound", "rejected", "near", "missing", "near", "far",
        ]
        .map(|key| protocols.nd_lookup_tag(key).unwrap());
        assert_eq!(table.resolution_keys(&labels), ["near", "far"]);
        assert_eq!(table.resolution_keys(&[]), ["far", "other", "near"]);
        assert_eq!(table.bindings().len(), 1);
        assert!(!protocols.admits_nd_node(&NodeId("near".into())));
        let different =
            DiscoveryTable::with_nd_features(Some(["nd1.7".into(), "ndp.000000000000".into()]));
        let foreign = different.protocols().nd_lookup_tag("near").unwrap();
        assert!(table.resolution_keys(&[foreign]).is_empty());
    }

    #[test]
    fn unbound_pubkeys_lists_only_live_unidentified_peers_newest_first() {
        let mut table = DiscoveryTable::default();
        let now = now_unix_seconds();
        table.insert_pubkey("old".into(), now + 10);
        table.insert_pubkey("new".into(), now + 20);
        table.insert_pubkey("dead".into(), now - 1);
        table.bind_node(NodeId("known".into()), "bound".into(), now + 30);
        assert_eq!(table.unbound_pubkeys(), vec!["new", "old"]);
        table.bind_node(NodeId("peer".into()), "new".into(), now + 20);
        assert_eq!(table.unbound_pubkeys(), vec!["old"]);
    }

    #[test]
    fn latest_binding_wins_and_retired_discovery_cannot_reappear() {
        let mut table = DiscoveryTable::default();
        let node = NodeId("node".into());
        let bind = |table: &mut DiscoveryTable, key: &str, epoch, created| {
            table.bind_node_with_stamp(
                node.clone(),
                key.into(),
                1000,
                key.into(),
                epoch,
                created,
                false,
                100,
            )
        };
        assert_eq!(
            bind(&mut table, "old", Some(10), 101).unwrap(),
            BindOutcome::New
        );
        assert!(matches!(
            bind(&mut table, "new", Some(10), 102).unwrap(),
            BindOutcome::Rebound { .. }
        ));
        assert!(bind(&mut table, "old", Some(10), 103).is_err());
        assert!(bind(&mut table, "stale", Some(9), 999).is_err());
        table.insert_pubkey_with_rank_at("old".into(), 1000, "old".into(), 100);
        assert!(!table.by_pubkey.contains_key("old"));
        // The old identity's replay window has elapsed; no permanent denylist.
        table.sweep_expired(1001);
        assert!(!table.is_superseded("old"));
    }
    #[test]
    fn legacy_events_use_created_at_when_joined_at_is_absent() {
        let mut table = DiscoveryTable::default();
        let node = NodeId("legacy".into());
        table
            .bind_node_with_stamp(
                node.clone(),
                "a".into(),
                1000,
                "a".into(),
                None,
                101,
                false,
                100,
            )
            .unwrap();
        assert!(table
            .bind_node_with_stamp(
                node.clone(),
                "b".into(),
                1000,
                "b".into(),
                None,
                101,
                false,
                100
            )
            .is_err());
        assert!(table
            .bind_node_with_stamp(node, "b".into(), 1000, "b".into(), None, 102, false, 100)
            .is_ok());
    }
    #[test]
    fn authenticated_requested_response_rebinds_even_with_clock_rollback_or_no_joined_at() {
        for joined in [None, Some(50), Some(100)] {
            let mut t = DiscoveryTable::default();
            let node = NodeId("legacy".into());
            t.bind_node_with_stamp(
                node.clone(),
                "old".into(),
                1000,
                "r".into(),
                Some(100),
                200,
                false,
                100,
            )
            .unwrap();
            assert!(t
                .bind_node_with_stamp(
                    node.clone(),
                    "new".into(),
                    1000,
                    "r".into(),
                    joined,
                    100,
                    false,
                    100
                )
                .is_err());
            assert!(matches!(
                t.bind_node_with_stamp(
                    node.clone(),
                    "new".into(),
                    1000,
                    "r".into(),
                    joined,
                    100,
                    true,
                    100
                )
                .unwrap(),
                BindOutcome::Rebound { .. }
            ));
            assert_eq!(t.node_to_pubkey[&node].pubkey, "new");
            assert!(t
                .bind_node_with_stamp(
                    node,
                    "old".into(),
                    1000,
                    "r".into(),
                    Some(100),
                    200,
                    false,
                    100
                )
                .is_err());
        }
    }
}
