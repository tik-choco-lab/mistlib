use super::{share_track, LocalTrack, Peer, TrackEncoding, WasmWebRtcTransport};
use js_sys::{Array, Object, Reflect};
use mistlib_core::transport::{track_audience::TrackAudience, track_id as wire_track_id};
use mistlib_core::types::NodeId;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{
    MediaStream, MediaStreamTrack, RtcRtpSender, RtcRtpTransceiverInit, RtcSignalingState,
};

/// Peers whose senders changed and that need a new offer.
pub type ChangedPeers = Vec<(NodeId, Arc<Peer>)>;

impl WasmWebRtcTransport {
    pub(super) fn attach_published_tracks_to_peer(
        &self,
        remote_id: &NodeId,
        peer: &Arc<Peer>,
    ) -> Result<bool, JsValue> {
        if peer.pc.signaling_state() == RtcSignalingState::Closed {
            return Ok(false);
        }
        let tracks: Vec<(String, MediaStreamTrack)> = {
            let lock = self.local_tracks.read().unwrap_or_else(|e| e.into_inner());
            lock.iter()
                .filter(|(_, local)| local.published && local.audience.allows(remote_id))
                .map(|(track_id, local)| (track_id.clone(), share_track(&local.track)))
                .collect()
        };

        // Extract mutations before calling browser APIs; negotiation/media
        // callbacks must be able to consult the sender registry.
        let (removed, existing) = {
            let mut senders = self.peer_senders.write().unwrap_or_else(|e| e.into_inner());
            let peer_senders = senders.entry(remote_id.clone()).or_default();
            let removed_ids: Vec<_> = peer_senders
                .keys()
                .filter(|id| !tracks.iter().any(|(track_id, _)| track_id == *id))
                .cloned()
                .collect();
            let removed: Vec<_> = removed_ids
                .into_iter()
                .filter_map(|id| peer_senders.remove(&id))
                .collect();
            let existing: std::collections::HashSet<_> = peer_senders.keys().cloned().collect();
            (removed, existing)
        };
        let mut changed = !removed.is_empty();
        for sender in removed {
            peer.pc.remove_track(&sender);
        }

        for (track_id, track) in tracks {
            if existing.contains(&track_id) {
                continue;
            }
            let stream = MediaStream::new()?;
            stream.add_track(&track);
            let sender = add_sender(peer, &track, &stream);
            peer.set_sent_track_id(&sender, &track_id);
            self.peer_senders
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .entry(remote_id.clone())
                .or_default()
                .insert(track_id.clone(), sender.clone());
            self.spawn_sender_encoding_update(remote_id, &track_id, sender);
            changed = true;
        }

        Ok(changed)
    }

    fn senders_for_local_track(&self, track_id: &str) -> Vec<(NodeId, RtcRtpSender)> {
        self.peer_senders
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|(node_id, senders)| {
                senders
                    .get(track_id)
                    .cloned()
                    .map(|sender| (node_id.clone(), sender))
            })
            .collect()
    }

    fn replace_track_for_existing_senders(&self, track_id: &str, track: &MediaStreamTrack) {
        for (node_id, sender) in self.senders_for_local_track(track_id) {
            let track = share_track(track);
            let track_id = track_id.to_string();
            wasm_bindgen_futures::spawn_local(async move {
                if let Err(err) = JsFuture::from(sender.replace_track(Some(&track))).await {
                    tracing::error!(
                        "Failed to replace local track {} for peer {}: {:?}",
                        track_id,
                        node_id.0,
                        err
                    );
                }
            });
        }
    }

    pub fn register_local_track(
        &self,
        track_id: String,
        track: MediaStreamTrack,
    ) -> mistlib_core::error::Result<()> {
        wire_track_id::validate(&track_id)?;
        let kind = track.kind();
        let published = {
            let mut lock = self.local_tracks.write().unwrap_or_else(|e| e.into_inner());
            match lock.entry(track_id.clone()) {
                Entry::Occupied(mut entry) => {
                    let local = entry.get_mut();
                    if local.published && local.kind != kind {
                        // A sender cannot change its media kind.
                        return Err(mistlib_core::error::MistError::Internal(format!(
                            "Local track {track_id} is published with another kind; unpublish it first"
                        )));
                    }
                    local.track = share_track(&track);
                    local.kind = kind;
                    local.published
                }
                Entry::Vacant(entry) => {
                    entry.insert(LocalTrack {
                        track: share_track(&track),
                        kind,
                        published: false,
                        audience: TrackAudience::default(),
                        encoding: None,
                        encoding_updates: Default::default(),
                    });
                    false
                }
            }
        };

        if published {
            self.replace_track_for_existing_senders(&track_id, &track);
        }

        Ok(())
    }

    pub fn set_local_track_audience(
        self: &Arc<Self>,
        track_id: &str,
        nodes: Option<Vec<NodeId>>,
    ) -> mistlib_core::error::Result<()> {
        {
            let mut tracks = self.local_tracks.write().unwrap_or_else(|e| e.into_inner());
            let entry = tracks.get_mut(track_id).ok_or_else(|| {
                mistlib_core::error::MistError::Internal(format!(
                    "Unknown local track: {}",
                    track_id
                ))
            })?;
            entry.audience = TrackAudience::new(nodes);
            if !entry.published {
                return Ok(());
            }
        }
        let peers: Vec<_> = self
            .peers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(id, peer)| (id.clone(), peer.clone()))
            .collect();
        for (node, peer) in peers {
            let changed = self
                .attach_published_tracks_to_peer(&node, &peer)
                .map_err(|e| mistlib_core::error::MistError::Internal(format!("{:?}", e)))?;
            if changed {
                let transport = self.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    transport.reconcile_peer_tracks(&node).await;
                });
            }
        }
        Ok(())
    }

    pub fn set_local_track_encoding(
        &self,
        track_id: &str,
        encoding: TrackEncoding,
    ) -> mistlib_core::error::Result<()> {
        {
            let mut tracks = self.local_tracks.write().unwrap_or_else(|e| e.into_inner());
            let entry = tracks.get_mut(track_id).ok_or_else(|| {
                mistlib_core::error::MistError::Internal(format!("Unknown local track: {track_id}"))
            })?;
            // Keep an explicit clear so it can be retried if the encodings are empty.
            entry.encoding = Some(encoding);
        }
        for (remote_id, sender) in self.senders_for_local_track(track_id) {
            self.spawn_sender_encoding_update(&remote_id, track_id, sender);
        }
        Ok(())
    }

    pub(super) fn reapply_peer_track_encodings(&self, remote_id: &NodeId) {
        let senders = self
            .peer_senders
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(remote_id)
            .cloned();
        if let Some(senders) = senders {
            for (track_id, sender) in senders {
                self.spawn_sender_encoding_update(remote_id, &track_id, sender);
            }
        }
    }

    fn spawn_sender_encoding_update(
        &self,
        remote_id: &NodeId,
        track_id: &str,
        sender: RtcRtpSender,
    ) {
        let (encoding, updates) = {
            let tracks = self.local_tracks.read().unwrap_or_else(|e| e.into_inner());
            let Some(track) = tracks.get(track_id) else {
                return;
            };
            let Some(encoding) = track.encoding.clone() else {
                return;
            };
            (encoding, track.encoding_updates.clone())
        };
        let remote_id = remote_id.clone();
        let track_id = track_id.to_owned();
        spawn_local(async move {
            // Wait for earlier setParameters calls to settle before reading parameters.
            let _update = updates.lock().await;
            if let Err(err) = apply_sender_encoding(&sender, &encoding).await {
                tracing::warn!(
                    "Failed to apply local track encoding for {} to peer {}: {:?}",
                    track_id,
                    remote_id.0,
                    err
                );
            }
        });
    }

    /// Marks the track published and attaches it to every connected peer in
    /// its audience. Synchronous, so a later call for the same id always sees
    /// the result; pass the peers to `renegotiate_changed_peers`.
    pub fn start_publishing(&self, track_id: &str) -> mistlib_core::error::Result<ChangedPeers> {
        self.set_published(track_id, true)?;
        Ok(self.sync_all_peers())
    }

    /// Counterpart of `start_publishing`. The track stays registered.
    pub fn stop_publishing(&self, track_id: &str) -> mistlib_core::error::Result<ChangedPeers> {
        self.set_published(track_id, false)?;
        Ok(self.sync_all_peers())
    }

    /// Unpublishes the track and drops its registration, audience and limits.
    pub fn forget_local_track(&self, track_id: &str) -> mistlib_core::error::Result<ChangedPeers> {
        let removed = self
            .local_tracks
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(track_id);
        if removed.is_none() {
            return Err(unknown_local_track(track_id));
        }
        Ok(self.sync_all_peers())
    }

    fn set_published(&self, track_id: &str, published: bool) -> mistlib_core::error::Result<()> {
        self.local_tracks
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(track_id)
            .ok_or_else(|| unknown_local_track(track_id))?
            .published = published;
        Ok(())
    }

    /// Brings the senders of every connected peer in line with the published
    /// tracks. A failing peer is deferred, not allowed to block the others.
    fn sync_all_peers(&self) -> ChangedPeers {
        let peers: ChangedPeers = self
            .peers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(node_id, peer)| (node_id.clone(), peer.clone()))
            .collect();
        peers
            .into_iter()
            .filter(|(node_id, peer)| {
                self.attach_published_tracks_to_peer(node_id, peer)
                    .unwrap_or_else(|err| {
                        tracing::warn!("Deferred media sync with {}: {:?}", node_id.0, err);
                        true
                    })
            })
            .collect()
    }

    /// A renegotiation rejection here is almost always a transient peer state
    /// (ICE-disconnected recovery grace, a non-Stable signaling moment) -- the
    /// senders were already changed, so don't fail the publish/unpublish over
    /// it: mark the peer for reconciliation and let the ICE-Connected hook
    /// (`reconcile_peer_tracks`) renegotiate once it recovers. A peer that
    /// never recovers is torn down by the sweeper and re-handshakes as a fresh
    /// `Peer`, which attaches published tracks in `create_pc` before its first
    /// negotiation instead.
    pub async fn renegotiate_changed_peers(&self, changed: ChangedPeers) {
        for (node_id, peer) in changed {
            if let Err(err) = self.renegotiate_peer(&node_id, &peer).await {
                peer.needs_track_reconcile
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                tracing::info!(
                    "Deferred local track change for {} ({}); will renegotiate on recovery",
                    node_id.0,
                    err
                );
            }
        }
    }

    /// `true` if at least one local track is currently published to `remote_id`
    /// (published and the peer is in its audience). Used by
    /// `handle_offer` to decide whether a brand-new peer we just *answered*
    /// needs a follow-up offer of our own -- mirrors `mistlib-native`'s
    /// `has_published_tracks` (see `signaling::handle_offer` there for the
    /// JSEP reasoning: an answer cannot introduce m-lines beyond the remote's
    /// offer, so tracks attached in `create_pc` aren't negotiated by the
    /// answer alone).
    pub(super) fn has_published_tracks(&self, remote_id: &NodeId) -> bool {
        self.local_tracks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|track| track.published && track.audience.allows(remote_id))
    }

    /// Recovery-path counterpart to the per-peer renegotiation in
    /// `publish_local_track`/`unpublish_local_track`: re-attaches any
    /// published track this peer is missing a sender for, then renegotiates
    /// unconditionally -- the caller (the ICE-Connected arm in
    /// `Peer::setup_handlers`, via `Peer::needs_track_reconcile`) only fires
    /// this when a track change already happened without its renegotiation,
    /// so "no newly attached track" does not mean "nothing to renegotiate".
    /// On failure the flag is re-set so the next recovery event retries,
    /// rather than losing the track change after all.
    pub(crate) async fn reconcile_peer_tracks(&self, node: &NodeId) {
        let peer = {
            let peers = self.peers.read().unwrap_or_else(|e| e.into_inner());
            peers.get(node).cloned()
        };
        // Peer already swept/replaced: nothing to reconcile -- a fresh peer
        // gets published tracks attached in `create_pc` pre-negotiation.
        let Some(peer) = peer else { return };

        if let Err(err) = self.attach_published_tracks_to_peer(node, &peer) {
            tracing::warn!(
                "Failed to re-attach published tracks to {} during reconcile: {:?}",
                node.0,
                err
            );
        }

        match self.renegotiate_peer(node, &peer).await {
            Ok(()) => {
                tracing::info!(
                    "Reconciled deferred track changes with {} after recovery",
                    node.0
                );
            }
            Err(err) => {
                peer.needs_track_reconcile
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                tracing::debug!(
                    "Track reconcile with {} deferred again ({}); will retry on next recovery",
                    node.0,
                    err
                );
            }
        }
    }

    pub fn set_local_track_enabled(
        &self,
        track_id: &str,
        enabled: bool,
    ) -> mistlib_core::error::Result<()> {
        // Senders use the registered track itself, so this covers them too.
        let local_track = {
            let lock = self.local_tracks.read().unwrap_or_else(|e| e.into_inner());
            let entry = lock.get(track_id).ok_or_else(|| {
                mistlib_core::error::MistError::Internal(format!(
                    "Unknown local track: {}",
                    track_id
                ))
            })?;
            share_track(&entry.track)
        };
        local_track.set_enabled(enabled);

        Ok(())
    }

    pub fn get_local_track(&self, track_id: &str) -> Option<MediaStreamTrack> {
        self.local_tracks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(track_id)
            .map(|entry| share_track(&entry.track))
    }
}

fn unknown_local_track(track_id: &str) -> mistlib_core::error::MistError {
    mistlib_core::error::MistError::Internal(format!("Unknown local track: {track_id}"))
}

/// `addTrack` throws if the PC already sends the same track, which happens when
/// the host registers one track under two ids. `addTransceiver` allows it.
fn add_sender(peer: &Peer, track: &MediaStreamTrack, stream: &MediaStream) -> RtcRtpSender {
    let already_sent = peer.pc.get_senders().iter().any(|sender| {
        let sender: RtcRtpSender = sender.unchecked_into();
        sender.track().as_ref() == Some(track)
    });
    if !already_sent {
        return peer.pc.add_track_0(track, stream);
    }
    let init = RtcRtpTransceiverInit::new();
    init.set_streams(&Array::of1(stream));
    peer.pc
        .add_transceiver_with_media_stream_track_and_init(track, &init)
        .sender()
}

async fn apply_sender_encoding(
    sender: &RtcRtpSender,
    encoding: &TrackEncoding,
) -> Result<(), JsValue> {
    let params = sender.get_parameters();
    let encodings: Array = Reflect::get(&params, &JsValue::from_str("encodings"))?.dyn_into()?;
    if encodings.length() == 0 {
        // Some browsers expose encodings only after negotiation.
        return Ok(());
    }

    let max_bitrate = encoding.max_bitrate_bps.map(JsValue::from);
    let max_framerate = encoding.max_framerate.map(JsValue::from);
    let mut changed = false;
    for entry in encodings.iter() {
        let entry: Object = entry.dyn_into()?;
        changed |= update_encoding_property(&entry, "maxBitrate", max_bitrate.as_ref())?;
        changed |= update_encoding_property(&entry, "maxFramerate", max_framerate.as_ref())?;
    }
    if let Some(preference) = &encoding.degradation_preference {
        changed |= update_encoding_property(
            params.as_ref(),
            "degradationPreference",
            Some(&JsValue::from_str(preference)),
        )?;
    }
    if changed {
        JsFuture::from(sender.set_parameters_with_parameters(&params)).await?;
    }
    Ok(())
}

fn update_encoding_property(
    object: &Object,
    name: &str,
    value: Option<&JsValue>,
) -> Result<bool, JsValue> {
    let key = JsValue::from_str(name);
    let updated = match value {
        Some(value) if Reflect::get(object, &key)? != *value => Reflect::set(object, &key, value)?,
        None if Reflect::has(object, &key)? => Reflect::delete_property(object, &key)?,
        _ => return Ok(false),
    };
    if !updated {
        return Err(JsValue::from_str(&format!("Could not update {name}")));
    }
    Ok(true)
}
