//! Native-side counterpart of `mistlib-wasm`'s `publish_local_track`/
//! `unpublish_local_track` (`mistlib-wasm/src/transport/webrtc.rs`): lets an
//! app publish a local media track (e.g. a received screen-share re-encoded
//! for cascade/SFU relay -- a native peer joins a room as an ordinary member
//! and rebroadcasts a track it received from elsewhere, such as a VRChat
//! screen share, to every other peer in that room) into a `WebRtcTransport`'s
//! room. Every peer already connected gets the track attached and its
//! connection renegotiated; every peer that connects afterward gets it
//! automatically via the new-peer hook in `connection::create_pc`, with no
//! extra action required from the caller.
//!
//! Mirrors mistlib-wasm's design one-for-one:
//! - `published_tracks`/`published_senders` bookkeeping mirrors wasm's
//!   `local_tracks`/`peer_senders`.
//! - `attach_published_tracks_to_peer` mirrors wasm's function of the same
//!   name.
//! - `publish_local_track`/`unpublish_local_track` mirror wasm's functions of
//!   the same name, including the tolerant renegotiation: a rejected offer is
//!   deferred (`Peer::needs_track_reconcile`, retried by the sweeper) instead
//!   of failing the call.
//! - `set_local_track_audience` mirrors wasm's function of the same name: a
//!   track is only attached to peers in its audience (`None` = every peer,
//!   `Some([])` = nobody), whether it is published before or after the
//!   audience is set, and for peers that connect later.

use std::collections::HashMap;
use std::sync::Arc;

use mistlib_core::transport::{track_audience::TrackAudience, track_id};
use mistlib_core::types::NodeId;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::TrackLocal;

use super::{Peer, PublishedSender, RegisteredTrack, WebRtcTransport};
use crate::transports::media_packet;
use rtcp::payload_feedbacks::{
    full_intra_request::FullIntraRequest, picture_loss_indication::PictureLossIndication,
};
use webrtc::rtp_transceiver::{rtp_codec::RTPCodecType, rtp_sender::RTCRtpSender};

fn targets_sender(packet: &dyn rtcp::packet::Packet, ssrcs: &[u32]) -> bool {
    if let Some(pli) = packet.as_any().downcast_ref::<PictureLossIndication>() {
        ssrcs.contains(&pli.media_ssrc)
    } else if let Some(fir) = packet.as_any().downcast_ref::<FullIntraRequest>() {
        fir.fir.iter().any(|entry| ssrcs.contains(&entry.ssrc))
    } else {
        false
    }
}

fn terminal_rtcp_error(error: &webrtc::Error) -> bool {
    use webrtc::{interceptor::Error as I, srtp::Error as S, Error as W};
    match error {
        W::ErrConnectionClosed | W::ErrClosedPipe | W::ErrRTPSenderStopped => true,
        W::Util(error) | W::Interceptor(I::Util(error)) => terminal_util_error(error),
        W::Srtp(error) | W::Interceptor(I::Srtp(error)) => match error {
            S::ErrStreamAlreadyClosed | S::SessionEof | S::SessionSrtpAlreadyClosed => true,
            S::Util(error) => terminal_util_error(error),
            _ => false,
        },
        W::Interceptor(I::ErrIoEOF) => true,
        _ => false,
    }
}

fn terminal_util_error(error: &util::Error) -> bool {
    use std::io::ErrorKind;
    use util::Error as U;
    match error {
        U::ErrBufferClosed
        | U::ErrAlreadyClosed
        | U::ErrUseClosedNetworkConn
        | U::ErrClosedListener
        | U::ErrClosedListenerAcceptCh => true,
        U::Io(error) => matches!(
            error.0.kind(),
            ErrorKind::UnexpectedEof
                | ErrorKind::BrokenPipe
                | ErrorKind::NotConnected
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionReset
        ),
        // SrtpWriterFuture wraps its WebRTC error in interceptor::Util(Std).
        U::Std(_) => error
            .downcast_ref::<webrtc::Error>()
            .is_some_and(terminal_rtcp_error),
        _ => false,
    }
}

async fn read_feedback<F, Fut>(mut read: F, ssrcs: &[u32], mut notify: impl FnMut())
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<
        Output = webrtc::error::Result<(
            Vec<Box<dyn rtcp::packet::Packet + Send + Sync>>,
            webrtc::interceptor::Attributes,
        )>,
    >,
{
    use std::time::{Duration, Instant};
    let mut last_warn: Option<Instant> = None;
    loop {
        match read().await {
            Ok((packets, _)) => {
                if packets.iter().any(|p| targets_sender(p.as_ref(), ssrcs)) {
                    notify();
                }
            }
            Err(error) if terminal_rtcp_error(&error) => return,
            Err(error) => {
                if last_warn.is_none_or(|last| last.elapsed() >= Duration::from_secs(5)) {
                    last_warn = Some(Instant::now());
                    tracing::warn!(%error, ?ssrcs, "Recoverable WebRTC RTCP read error");
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

fn feedback_reader(
    sender: Arc<RTCRtpSender>,
    room: String,
    remote: NodeId,
    track: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Leave RTCP available to existing raw-PC consumers until the app opts in.
        let mut handler = media_packet::FEEDBACK.subscribe();
        if handler.wait_for(|h| h.is_some()).await.is_err() {
            return;
        }
        loop {
            let ssrcs: Vec<_> = sender
                .get_parameters()
                .await
                .encodings
                .iter()
                .map(|e| e.ssrc)
                .collect();
            read_feedback(
                || sender.read_rtcp(),
                &ssrcs,
                || {
                    media_packet::keyframe_requested(&room, &remote, &track, None);
                },
            )
            .await;
            // Terminal read: stop reading until the app (re)registers its handler.
            // The task is aborted when the published sender is removed.
            if handler.changed().await.is_err() || handler.wait_for(|h| h.is_some()).await.is_err()
            {
                return;
            }
        }
    })
}

type ChangedPeers = Vec<(NodeId, Arc<Peer>)>;

impl WebRtcTransport {
    pub(crate) async fn request_keyframe(
        &self,
        node: &NodeId,
        requested_id: &str,
    ) -> crate::Result<()> {
        let peer = self
            .peers
            .read()
            .await
            .get(node)
            .cloned()
            .ok_or_else(|| crate::MistError::NodeNotFound(node.clone()))?;
        for receiver in peer.pc.get_receivers().await {
            for track in receiver.tracks().await {
                if track_id::decode(&track.id()) == requested_id
                    && track.kind() == RTPCodecType::Video
                {
                    return crate::media::stream::try_send_pli(&peer.pc, track.ssrc())
                        .await
                        .map_err(Into::into);
                }
            }
        }
        Err(crate::MistError::Internal(format!(
            "Unknown remote video track: {requested_id}"
        )))
    }

    fn end_ice_quic_tracks(&self, track: &str, remove: impl Fn(&NodeId) -> bool) {
        if let Some(quic) = self.ice_quic_media.get().and_then(std::sync::Weak::upgrade) {
            quic.end_tracks(track, remove);
        }
    }

    /// `true` if at least one track is currently published to `remote_id`
    /// (published and the peer is in its audience). Used by
    /// `signaling::handle_offer` to decide whether a brand-new peer needs a
    /// follow-up renegotiation after its first answer (see the comment
    /// there for why that step can't be folded into the answer itself).
    pub(crate) fn has_published_tracks_for(&self, remote_id: &NodeId) -> bool {
        let published = self.published_tracks.read().unwrap();
        let registered = self.registered_tracks.read().unwrap();
        published
            .keys()
            .any(|id| Self::audience_allows(&registered, id, remote_id))
    }

    fn audience_allows(
        registered: &HashMap<String, RegisteredTrack>,
        track_id: &str,
        remote_id: &NodeId,
    ) -> bool {
        registered
            .get(track_id)
            .is_none_or(|entry| entry.audience.allows(remote_id))
    }

    /// Brings `peer`'s senders in line with the published tracks it is in the
    /// audience of: attaches the missing ones, swaps a replaced track and
    /// removes senders it should no longer have. Returns `true` if a sender
    /// was added or removed, so the caller can renegotiate. Called from
    /// `connection::create_pc` (the new-peer hook -- attach before the peer's
    /// first offer/answer, mirroring mistlib-wasm's `create_pc`).
    pub(crate) async fn attach_published_tracks_to_peer(
        &self,
        remote_id: &NodeId,
        peer: &Arc<Peer>,
    ) -> crate::error::Result<bool> {
        let _changes = self.media_changes.lock().await;
        self.sync_peer_tracks(remote_id, peer).await
    }

    /// Re-syncs one just-registered peer against the *current* audience.
    /// `create_pc` attaches tracks before the peer is visible in `peers`, so
    /// an audience change in that window (which iterates `peers`) would miss
    /// it. Callers run this right after inserting the peer and before the
    /// first offer/answer, so any attach or detach rides on that negotiation;
    /// no extra renegotiation is needed.
    pub(crate) async fn resync_registered_peer(&self, remote_id: &NodeId, peer: &Arc<Peer>) {
        let _changes = self.media_changes.lock().await;
        if let Err(err) = self.sync_peer_tracks(remote_id, peer).await {
            tracing::info!("Deferred media sync with new peer {}: {}", remote_id, err);
            peer.needs_track_reconcile
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    async fn sync_peer_tracks(
        &self,
        remote_id: &NodeId,
        peer: &Arc<Peer>,
    ) -> crate::error::Result<bool> {
        let tracks: Vec<(String, Arc<TrackLocalStaticRTP>)> = {
            let published = self.published_tracks.read().unwrap();
            let registered = self.registered_tracks.read().unwrap();
            published
                .iter()
                .filter(|(id, _)| Self::audience_allows(&registered, id, remote_id))
                .map(|(id, track)| (id.clone(), track.clone()))
                .collect()
        };

        let mut changed = false;
        let mut senders = self.published_senders.write().await;
        if tracks.is_empty() && !senders.contains_key(remote_id) {
            return Ok(false);
        }
        let peer_senders = senders.entry(remote_id.clone()).or_default();

        let removed: Vec<String> = peer_senders
            .keys()
            .filter(|id| !tracks.iter().any(|(track_id, _)| track_id == *id))
            .cloned()
            .collect();
        for id in removed {
            if let Some(sender) = peer_senders.get(&id) {
                peer.pc.remove_track(&sender.sender).await?;
            }
            peer_senders.remove(&id);
            changed = true;
        }
        for (track_id, track) in tracks {
            let track = track as Arc<dyn TrackLocal + Send + Sync>;
            if let Some(sender) = peer_senders.get(&track_id) {
                let sender = &sender.sender;
                let same = sender
                    .track()
                    .await
                    .is_some_and(|old| std::ptr::addr_eq(Arc::as_ptr(&old), Arc::as_ptr(&track)));
                if !same {
                    sender.replace_track(Some(track)).await?;
                }
                continue;
            }
            let video = track.kind() == RTPCodecType::Video;
            let sender = peer.add_local_track(track).await?;
            let feedback = video.then(|| {
                feedback_reader(
                    sender.clone(),
                    self.get_room_id(),
                    remote_id.clone(),
                    track_id.clone(),
                )
            });
            peer_senders.insert(track_id, PublishedSender { sender, feedback });
            changed = true;
        }

        Ok(changed)
    }

    /// Syncs every connected peer; returns those whose senders changed (or
    /// failed to sync). A failing peer is deferred, not allowed to fail the
    /// whole call.
    async fn sync_all_peers(&self) -> ChangedPeers {
        let peers = self.peers.read().await.clone();
        let mut changed = Vec::new();
        for (node, peer) in peers {
            match self.sync_peer_tracks(&node, &peer).await {
                Ok(false) => {}
                Ok(true) => changed.push((node, peer)),
                Err(err) => {
                    tracing::info!("Deferred media sync with {}: {}", node, err);
                    changed.push((node, peer));
                }
            }
        }
        changed
    }

    /// Renegotiates the peers `sync_all_peers` reported. Runs after
    /// `media_changes` is released; a rejected offer stays flagged on the peer
    /// and is retried (`PeerSharedHandles::reconcile_track_offer`, sweeper).
    async fn reconcile_changed_peers(&self, changed: ChangedPeers) {
        for (node, peer) in changed {
            peer.needs_track_reconcile
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.peer_handles()
                .reconcile_track_offer(&node, &peer)
                .await;
        }
    }

    // Call under the published write guard, in published -> registered lock order.
    fn invalidate_publication(&self, track_id: &str) {
        if let Some(entry) = self.registered_tracks.write().unwrap().get_mut(track_id) {
            entry.generation = Arc::new(());
        }
    }

    fn register_track(&self, track: &TrackLocalStaticRTP) -> crate::error::Result<()> {
        track_id::validate(track.id())?;
        let published = self.published_tracks.read().unwrap();
        if published
            .get(track.id())
            .is_some_and(|old| old.kind() != track.kind())
        {
            // A sender cannot change its media kind.
            return Err(crate::error::MistError::Internal(format!(
                "Local track {} is published with another kind; unpublish it first",
                track.id()
            )));
        }
        self.registered_tracks
            .write()
            .unwrap()
            .entry(track.id().to_string())
            .or_default();
        Ok(())
    }

    /// Registers or replaces a track without publishing it, keeping its
    /// audience and publication state. Lets the audience be set before the
    /// first publish.
    pub async fn register_local_track(
        &self,
        track: Arc<TrackLocalStaticRTP>,
    ) -> crate::error::Result<()> {
        let changed = {
            let _changes = self.media_changes.lock().await;
            let id = track.id().to_string();
            self.register_track(&track)?;
            if let Some(entry) = self.published_tracks.write().unwrap().get_mut(&id) {
                if !Arc::ptr_eq(entry, &track) {
                    self.invalidate_publication(&id);
                    self.end_ice_quic_tracks(&id, |_| true);
                }
                *entry = track;
            }
            self.sync_all_peers().await
        };
        self.reconcile_changed_peers(changed).await;
        Ok(())
    }

    /// Limits `track_id` to `nodes`: `None` = every peer (the default),
    /// `Some([])` = nobody. Works on a registered track whether or not it is
    /// published; a published track is detached from peers that left the
    /// audience and attached to peers that joined it, with renegotiation.
    pub async fn set_local_track_audience(
        &self,
        track_id: &str,
        nodes: Option<Vec<NodeId>>,
    ) -> crate::error::Result<()> {
        let changed = {
            let _changes = self.media_changes.lock().await;
            {
                let mut tracks = self.registered_tracks.write().unwrap();
                let entry = tracks.get_mut(track_id).ok_or_else(|| {
                    crate::error::MistError::Internal(format!("Unknown local track: {}", track_id))
                })?;
                let audience = TrackAudience::new(nodes);
                if entry.audience != audience {
                    entry.generation = Arc::new(());
                    entry.audience = audience;
                    self.end_ice_quic_tracks(track_id, |peer| !entry.audience.allows(peer));
                }
            }
            self.sync_all_peers().await
        };
        self.reconcile_changed_peers(changed).await;
        Ok(())
    }

    /// Unpublishes and forgets `track_id`; its audience is cleared.
    pub async fn remove_local_track(&self, track_id: &str) -> crate::error::Result<()> {
        let changed = {
            let _changes = self.media_changes.lock().await;
            {
                let mut published = self.published_tracks.write().unwrap();
                let removed = self.registered_tracks.write().unwrap().remove(track_id);
                if removed.is_none() {
                    return Err(crate::error::MistError::Internal(format!(
                        "Unknown local track: {}",
                        track_id
                    )));
                }
                published.remove(track_id);
                self.end_ice_quic_tracks(track_id, |_| true);
            }
            self.sync_all_peers().await
        };
        self.reconcile_changed_peers(changed).await;
        Ok(())
    }

    /// Publishes `track` into this transport's room: every peer already
    /// connected (and in the track's audience, if one was set) gets it
    /// attached and its connection renegotiated (a fresh offer), and every
    /// peer that connects afterward gets it automatically at connection setup
    /// (`connection::create_pc`'s new-peer hook) -- no further action needed
    /// as new peers join. This is the building block behind cascade/SFU-style
    /// distribution: a native app re-publishing a track it received from one
    /// peer (e.g. a VRChat screen share received over tc-chat) so every other
    /// peer in the room gets it too, without each of them needing a direct
    /// connection to the original source.
    ///
    /// Publishing the same track id again just replaces the stored track
    /// (e.g. swapping in a new encoder instance) without re-attaching to
    /// peers that already have a sender for that id.
    pub async fn publish_local_track(
        &self,
        track: Arc<TrackLocalStaticRTP>,
    ) -> crate::error::Result<()> {
        let changed = {
            let _changes = self.media_changes.lock().await;
            self.register_track(&track)?;
            let track_id = track.id().to_string();
            {
                let mut published = self.published_tracks.write().unwrap();
                if published
                    .get(&track_id)
                    .is_some_and(|old| !Arc::ptr_eq(old, &track))
                {
                    self.invalidate_publication(&track_id);
                    self.end_ice_quic_tracks(&track_id, |_| true);
                }
                published.insert(track_id, track);
            }
            self.sync_all_peers().await
        };
        self.reconcile_changed_peers(changed).await;
        Ok(())
    }

    /// Reverses `publish_local_track`: removes `track` from the published
    /// set (so peers connecting from this point on no longer receive it),
    /// then removes the corresponding sender from every peer that has one
    /// and renegotiates. The track stays registered (audience kept).
    pub async fn unpublish_local_track(
        &self,
        track: Arc<TrackLocalStaticRTP>,
    ) -> crate::error::Result<()> {
        let changed = {
            let _changes = self.media_changes.lock().await;
            {
                let mut published = self.published_tracks.write().unwrap();
                published.remove(track.id());
                self.invalidate_publication(track.id());
                self.end_ice_quic_tracks(track.id(), |_| true);
            }
            self.sync_all_peers().await
        };
        self.reconcile_changed_peers(changed).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recoverable_rtcp_read_keeps_reader_alive_until_terminal_error() {
        use webrtc::interceptor::Error as I;
        let mut errors_and_packets = [
            Err(webrtc::Error::Interceptor(I::Util(
                util::Error::ErrBufferShort,
            ))),
            Ok((
                vec![Box::new(PictureLossIndication {
                    sender_ssrc: 1,
                    media_ssrc: 42,
                })
                    as Box<dyn rtcp::packet::Packet + Send + Sync>],
                Default::default(),
            )),
            Err(webrtc::Error::Interceptor(I::Util(util::Error::from_std(
                webrtc::Error::Srtp(webrtc::srtp::Error::SessionEof),
            )))),
        ]
        .into_iter();
        let mut notifications = 0;
        read_feedback(
            || std::future::ready(errors_and_packets.next().expect("reader must stop at EOF")),
            &[42],
            || notifications += 1,
        )
        .await;
        assert_eq!(notifications, 1);
        assert!(errors_and_packets.next().is_none());
    }
}
