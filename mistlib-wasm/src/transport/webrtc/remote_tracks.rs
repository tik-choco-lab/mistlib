//! Logical track ids in signaled SDP, and the added/removed lifecycle of the
//! tracks a peer sends us.

use super::{share_track, Peer};
use mistlib_core::events::{MEDIA_EVENT_TRACK_ADDED, MEDIA_EVENT_TRACK_REMOVED};
use mistlib_core::transport::track_id;
use mistlib_core::types::NodeId;
use std::collections::HashMap;
use std::sync::Arc;
use wasm_bindgen::{closure::Closure, JsCast};
use web_sys::{MediaStream, MediaStreamTrack, RtcRtpSender, RtcRtpTransceiver, RtcTrackEvent};

pub struct RemoteTrack {
    mid: String,
    track: MediaStreamTrack,
    stream: Option<MediaStream>,
    track_id: String,
    kind: String,
    from: NodeId,
    room_id: String,
}

impl RemoteTrack {
    fn emit(&self, event: u32) {
        crate::app::emit_media_track_event(
            event,
            self.from.clone(),
            self.track_id.clone(),
            self.kind.clone(),
            share_track(&self.track),
            self.stream.clone(),
            self.room_id.clone(),
        );
    }

    fn removed(self) {
        self.track.set_onended(None);
        self.emit(MEDIA_EVENT_TRACK_REMOVED);
    }
}

impl Peer {
    pub(super) fn set_sent_track_id(&self, sender: &RtcRtpSender, id: &str) {
        let mut sent = self
            .sent_track_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sent.retain(|(existing, _)| existing != sender);
        sent.push((sender.clone(), id.to_owned()));
    }

    /// The local description as it goes to the remote peer: the browser's
    /// random track ids are replaced by the logical ones. Call it after
    /// `setLocalDescription`, which assigns the mids; the browser itself always
    /// gets its own unmodified SDP.
    pub(super) fn signaled_sdp(&self, sdp: &str) -> String {
        let ids: HashMap<String, String> = {
            let sent = self
                .sent_track_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if sent.is_empty() {
                return sdp.to_owned();
            }
            self.pc
                .get_transceivers()
                .iter()
                .filter_map(|transceiver| {
                    let transceiver: RtcRtpTransceiver = transceiver.unchecked_into();
                    let sender = transceiver.sender();
                    let (_, id) = sent.iter().find(|(existing, _)| *existing == sender)?;
                    Some((transceiver.mid()?, id.clone()))
                })
                .collect()
        };
        track_id::rewrite_sdp(sdp, |mid, _| ids.get(mid?).cloned())
    }

    pub(super) fn add_remote_track(
        self: &Arc<Self>,
        ev: &RtcTrackEvent,
        from: &NodeId,
        room_id: &str,
    ) {
        // A description can retire one publication and start another with the
        // same id; report the end of the old one first.
        self.prune_remote_tracks();

        let track = ev.track();
        let mid = ev.transceiver().mid().unwrap_or_default();
        // `track.id` is not specified to follow the msid, so read the SDP.
        let track_id = self
            .pc
            .remote_description()
            .and_then(|description| track_id::from_sdp(&description.sdp(), &mid))
            .unwrap_or_else(|| track.id());
        let remote = RemoteTrack {
            mid,
            stream: ev.streams().get(0).dyn_into().ok(),
            track_id,
            kind: track.kind(),
            from: from.clone(),
            room_id: room_id.to_owned(),
            track: share_track(&track),
        };
        remote.emit(MEDIA_EVENT_TRACK_ADDED);

        let peer = Arc::downgrade(self);
        let ended = share_track(&track);
        let onended = Closure::once_into_js(move || {
            if let Some(peer) = peer.upgrade() {
                peer.remove_remote_tracks(|remote| remote.track == ended);
            }
        });
        track.set_onended(Some(onended.unchecked_ref()));

        let mut tracks = self.remote_tracks.lock().unwrap_or_else(|e| e.into_inner());
        tracks.retain(|existing| existing.track != track);
        tracks.push(remote);
    }

    /// Reports tracks the current remote description no longer sends. Browsers
    /// only mute a track when the sender removes it, and fire no `ended`.
    pub(super) fn prune_remote_tracks(&self) {
        if let Some(description) = self.pc.remote_description() {
            let sdp = description.sdp();
            self.remove_remote_tracks(|remote| !track_id::is_sending(&sdp, &remote.mid));
        }
    }

    /// `RTCPeerConnection.close()` fires no `ended` either.
    pub(super) fn remove_all_remote_tracks(&self) {
        self.remove_remote_tracks(|_| true);
    }

    fn remove_remote_tracks(&self, matches: impl Fn(&RemoteTrack) -> bool) {
        let removed: Vec<_> = {
            let mut tracks = self.remote_tracks.lock().unwrap_or_else(|e| e.into_inner());
            let (removed, kept) = std::mem::take(&mut *tracks).into_iter().partition(matches);
            *tracks = kept;
            removed
        };
        removed.into_iter().for_each(RemoteTrack::removed);
    }
}
