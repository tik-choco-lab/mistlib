//! Per-link media publications and bounded assembly of fragmented RTP packets.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use mistlib_core::error::{MistError, Result};
use mistlib_core::types::NodeId;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::link::{MediaIncoming, Publication};
use super::IceQuicLink;
use crate::transports::media_packet::{self, MediaPacketEvent, TrackDescriptor};

pub(super) const CHUNK: usize = media_packet::ICE_QUIC_SINGLE_DATAGRAM_RTP_HINT;
pub(super) const MAX_RTP: usize = 64 * CHUNK;
const PER_TRACK: usize = 8;
const PER_LINK: usize = 32;
pub(super) const EXPIRY: Duration = Duration::from_millis(500);
pub(super) const MAX_TRACKS: usize = 256;
const EARLY_PACKETS: usize = 16;

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Control {
    Announce(TrackDescriptor),
    End(u32),
    Keyframe(u32),
}

struct PartialPacket {
    track: u32,
    packet: u32,
    started: Instant,
    fragments: Vec<Option<Bytes>>,
    received: usize,
}

/// At most 2 MiB of fragment payload per link. Slots are in creation order.
#[derive(Default)]
pub(super) struct Reassembly(VecDeque<PartialPacket>);

impl Reassembly {
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.0.front().map(|p| p.started + EXPIRY)
    }

    pub(super) fn expire(&mut self, now: Instant) {
        while self.deadline().is_some_and(|deadline| deadline <= now) {
            self.0.pop_front();
        }
    }

    pub(super) fn push(&mut self, data: Bytes, now: Instant) -> Option<(u32, Bytes)> {
        let header = data.get(..10)?;
        let track = u32::from_be_bytes(header[..4].try_into().ok()?);
        let packet = u32::from_be_bytes(header[4..8].try_into().ok()?);
        let index = header[8] as usize;
        let count = header[9] as usize;
        let payload = data.slice(10..);
        if !(2..=MAX_RTP / CHUNK).contains(&count)
            || index >= count
            || payload.is_empty()
            || payload.len() > CHUNK
            || (index + 1 < count && payload.len() != CHUNK)
        {
            return None;
        }
        self.expire(now);
        let slot = match self
            .0
            .iter()
            .position(|p| (p.track, p.packet) == (track, packet))
        {
            Some(slot) => slot,
            None => {
                if self.0.iter().filter(|p| p.track == track).count() >= PER_TRACK {
                    let oldest = self.0.iter().position(|p| p.track == track).unwrap();
                    self.0.remove(oldest);
                } else if self.0.len() == PER_LINK {
                    self.0.pop_front();
                }
                self.0.push_back(PartialPacket {
                    track,
                    packet,
                    started: now,
                    fragments: vec![None; count],
                    received: 0,
                });
                self.0.len() - 1
            }
        };
        let partial = &mut self.0[slot];
        if partial.fragments.len() != count || partial.fragments[index].is_some() {
            return None;
        }
        partial.fragments[index] = Some(payload);
        partial.received += 1;
        if partial.received != count {
            return None;
        }
        let partial = self.0.remove(slot)?;
        let mut rtp = BytesMut::with_capacity(count * CHUNK);
        for fragment in partial.fragments {
            rtp.extend_from_slice(&fragment?);
        }
        Some((track, rtp.freeze()))
    }
}

/// Owned by exactly one link attempt. Identifiers never wrap or alias late datagrams.
#[derive(Default)]
pub(super) struct MediaTracks {
    outgoing: HashMap<String, Publication>,
    next: u32,
    incoming: HashMap<u32, TrackDescriptor>,
    highest: Option<u32>,
    early: VecDeque<(u32, Bytes)>,
}

impl MediaTracks {
    pub(super) fn send(
        &mut self,
        link: &IceQuicLink,
        desc: &TrackDescriptor,
        rtp: Bytes,
    ) -> Result<()> {
        let no = if let Some(publication) = self.outgoing.get(&desc.id) {
            publication.no
        } else {
            let no = self.next;
            if self.outgoing.len() >= MAX_TRACKS || no == u32::MAX || (!link.media_v2() && no > 255)
            {
                return Err(MistError::Internal(
                    "iq1 publication numbers exhausted".into(),
                ));
            }
            let mut announced = desc.clone();
            announced.no = no;
            let publication = link.announce(announced).map_err(super::peers::link_error)?;
            self.next += 1;
            self.outgoing.insert(desc.id.clone(), publication);
            no
        };
        link.send_media(no, rtp).map_err(super::peers::link_error)
    }

    pub(super) fn end(&mut self, track: &str) {
        if let Some(publication) = self.outgoing.remove(track) {
            publication.end();
        }
    }

    pub(super) fn request(&self, link: &IceQuicLink, track: &str) -> Result<()> {
        if !link.media_v2() {
            return Err(MistError::Network(
                "iq1 peer does not support keyframe requests".into(),
            ));
        }
        let desc = self
            .incoming
            .values()
            .find(|d| d.id == track && d.kind == "video")
            .ok_or_else(|| MistError::Internal(format!("Unknown remote video track: {track}")))?;
        link.control(&Control::Keyframe(desc.no))
            .map_err(super::peers::link_error)
    }

    pub(super) fn receive(&mut self, room: &str, peer: &NodeId, item: MediaIncoming, modern: bool) {
        match item {
            MediaIncoming::Announce(bytes) => {
                if let Ok(desc) = serde_json::from_slice::<TrackDescriptor>(&bytes) {
                    if desc.no <= 255 {
                        self.announce(room, peer, desc);
                    }
                }
            }
            MediaIncoming::Control(Control::Announce(desc)) => {
                if self.incoming.len() < MAX_TRACKS && self.highest.is_none_or(|n| desc.no > n) {
                    self.highest = Some(desc.no);
                    self.announce(room, peer, desc);
                }
            }
            MediaIncoming::Control(Control::End(no)) => {
                if let Some(desc) = self.incoming.remove(&no) {
                    media_packet::track_ended(room, peer, desc.id, desc.no);
                }
            }
            MediaIncoming::Control(Control::Keyframe(no)) => {
                if let Some((id, _)) = self
                    .outgoing
                    .iter()
                    .find(|(_, publication)| publication.no == no && publication.kind == "video")
                {
                    media_packet::keyframe_requested(room, peer, id, Some(no));
                }
            }
            MediaIncoming::Packet { track, rtp } => {
                if let Some(desc) = self.incoming.get(&track) {
                    emit(room, peer, desc, rtp);
                } else if !modern || self.highest.is_none_or(|n| track > n) {
                    // DATAGRAM may overtake the reliable announcement.
                    if self.early.len() == EARLY_PACKETS {
                        self.early.pop_front();
                    }
                    self.early.push_back((track, rtp));
                }
            }
        }
    }

    fn announce(&mut self, room: &str, peer: &NodeId, desc: TrackDescriptor) {
        self.early.retain(|(track, rtp)| {
            if *track == desc.no {
                emit(room, peer, &desc, rtp.clone());
                false
            } else {
                true
            }
        });
        self.incoming.insert(desc.no, desc);
    }

    pub(super) fn close(&mut self, room: &str, peer: &NodeId) {
        for (_, desc) in self.incoming.drain() {
            media_packet::track_ended(room, peer, desc.id, desc.no);
        }
    }
}

fn emit(room: &str, peer: &NodeId, desc: &TrackDescriptor, mut rtp: Bytes) {
    use webrtc::util::Unmarshal;
    if let Ok(packet) = webrtc::rtp::packet::Packet::unmarshal(&mut rtp) {
        media_packet::dispatch(MediaPacketEvent {
            room_id: room.into(),
            remote_id: peer.clone(),
            track_id: desc.id.clone(),
            publication: desc.no,
            stream_id: desc.stream_id.clone(),
            kind: desc.kind.clone(),
            mime_type: desc.mime_type.clone(),
            clock_rate: desc.clock_rate,
            channels: desc.channels,
            packet,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fragment(track: u32, packet: u32, index: u8, count: u8) -> Bytes {
        let mut result = Vec::from(track.to_be_bytes());
        result.extend_from_slice(&packet.to_be_bytes());
        result.extend_from_slice(&[index, count]);
        result.resize(10 + CHUNK, index);
        result.into()
    }

    #[test]
    fn malformed_fragments_do_not_consume_slots_or_poison_valid_packets() {
        let mut assembly = Reassembly::default();
        let now = Instant::now();
        for invalid in [
            fragment(1, 1, 0, 0),
            fragment(1, 1, 0, 1),
            fragment(1, 1, 2, 2),
            fragment(1, 1, 1, 3).slice(..10 + CHUNK - 1),
            fragment(1, 1, 1, 2).slice(..10),
        ] {
            assert!(assembly.push(invalid, now).is_none());
            assert!(assembly.deadline().is_none());
        }
        let mut oversize = fragment(1, 1, 1, 2).to_vec();
        oversize.push(0);
        assert!(assembly.push(oversize.into(), now).is_none());
        assert!(assembly.deadline().is_none());
        assert!(assembly.push(fragment(1, 1, 0, 2), now).is_none());
        assert!(assembly.push(fragment(1, 1, 1, 3), now).is_none());
        let (_, rtp) = assembly.push(fragment(1, 1, 1, 2), now).unwrap();
        assert_eq!(rtp.len(), CHUNK * 2);
    }

    #[test]
    fn reassembles_exactly_65536_bytes() {
        let mut assembly = Reassembly::default();
        let now = Instant::now();
        for index in (1..64).rev() {
            assert!(assembly.push(fragment(1, 0, index, 64), now).is_none());
        }
        let (track, rtp) = assembly.push(fragment(1, 0, 0, 64), now).unwrap();
        assert_eq!(track, 1);
        assert_eq!(rtp.len(), MAX_RTP);
        for (i, chunk) in rtp.chunks_exact(CHUNK).enumerate() {
            assert_eq!(chunk, vec![i as u8; CHUNK]);
        }
    }

    #[tokio::test]
    async fn keyframe_requests_only_target_active_video_publications() {
        use super::super::tests::{config, pair_with};
        let _handlers = media_packet::FEEDBACK_TEST.lock().await;
        let (tx, mut requests) = tokio::sync::mpsc::channel(8);
        crate::register_media_feedback_handler(tx);
        let (sender, _receiver) = pair_with(config(), config()).await;
        let mut tracks = MediaTracks::default();
        let mut desc = TrackDescriptor {
            no: 0,
            id: "audio".into(),
            stream_id: "stream".into(),
            kind: "audio".into(),
            mime_type: "audio/opus".into(),
            clock_rate: 48_000,
            channels: 2,
        };
        tracks
            .send(&sender, &desc, Bytes::from_static(b"audio"))
            .unwrap();
        desc.id = "video".into();
        desc.kind = "video".into();
        tracks
            .send(&sender, &desc, Bytes::from_static(b"video"))
            .unwrap();
        let peer = NodeId("keyframe-test".into());
        for no in [0, 2, u32::MAX] {
            tracks.receive(
                "room",
                &peer,
                MediaIncoming::Control(Control::Keyframe(no)),
                true,
            );
        }
        assert!(requests.try_recv().is_err());
        tracks.receive(
            "room",
            &peer,
            MediaIncoming::Control(Control::Keyframe(1)),
            true,
        );
        assert_eq!(
            requests.try_recv().unwrap(),
            media_packet::MediaFeedbackEvent::KeyframeRequest {
                room_id: "room".into(),
                remote_id: peer.clone(),
                track_id: "video".into(),
                publication: Some(1),
            }
        );
        tracks.end("video");
        // Retirement must be tested outside the coalescing window.
        tokio::time::sleep(Duration::from_millis(300)).await;
        tracks.receive(
            "room",
            &peer,
            MediaIncoming::Control(Control::Keyframe(1)),
            true,
        );
        assert!(requests.try_recv().is_err());
        media_packet::FEEDBACK.send_replace(None);
    }

    #[test]
    fn loss_expires_and_out_of_order_duplicates_do_not_complete_a_packet() {
        let mut assembly = Reassembly::default();
        let start = Instant::now();
        for index in [2, 0, 0] {
            assert!(assembly.push(fragment(1, 3, index, 3), start).is_none());
        }
        assert_eq!(assembly.deadline(), Some(start + EXPIRY));
        assembly.expire(start + EXPIRY);
        assert!(assembly.deadline().is_none());
        assert!(assembly
            .push(fragment(1, 3, 1, 3), start + EXPIRY)
            .is_none());
        for index in [2, 2, 1] {
            assert!(assembly
                .push(fragment(1, 4, index, 3), start + EXPIRY)
                .is_none());
        }
        let (track, data) = assembly.push(fragment(1, 4, 0, 3), start + EXPIRY).unwrap();
        assert_eq!(track, 1);
        for (i, chunk) in data.chunks_exact(CHUNK).enumerate() {
            assert_eq!(chunk, vec![i as u8; CHUNK]);
        }
    }

    #[tokio::test]
    async fn publication_numbers_cross_the_u8_boundary_only_on_negotiated_links() {
        use super::super::tests::{config, pair_with};
        let desc = TrackDescriptor {
            no: 0,
            id: "screen".into(),
            stream_id: "desktop".into(),
            kind: "video".into(),
            mime_type: "video/H264".into(),
            clock_rate: 90_000,
            channels: 0,
        };
        for media_v2 in [false, true] {
            let mut remote = config();
            remote.media_v2 = media_v2;
            let (sender, _receiver) = pair_with(config(), remote).await;
            let mut tracks = MediaTracks {
                next: 255,
                ..Default::default()
            };
            tracks
                .send(&sender, &desc, Bytes::from_static(b"first"))
                .unwrap();
            assert_eq!(tracks.outgoing["screen"].no, 255);
            tracks.end("screen");
            let result = tracks.send(&sender, &desc, Bytes::from_static(b"second"));
            assert_eq!(result.is_ok(), media_v2);
            if media_v2 {
                assert_eq!(tracks.outgoing["screen"].no, 256);
            }
        }
    }

    #[test]
    fn incomplete_packets_respect_both_slot_limits_and_maximum_size() {
        let mut assembly = Reassembly::default();
        let now = Instant::now();
        assert!(assembly.push(fragment(1, 1, 0, 65), now).is_none());
        assert!(assembly.deadline().is_none());
        for track in 0..10 {
            for packet in 0..20 {
                assert!(assembly.push(fragment(track, packet, 0, 64), now).is_none());
                assert!(assembly.0.len() <= PER_LINK);
                assert!(assembly.0.iter().filter(|p| p.track == track).count() <= PER_TRACK);
            }
        }
        assert_eq!(assembly.0.len(), PER_LINK);
        assert_eq!(assembly.0.back().unwrap().packet, 19);
    }
}
