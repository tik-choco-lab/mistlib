//! Unit coverage for the native-side track PUBLISH API
//! (`transports::webrtc::publish`): the `published_tracks`/`published_senders`
//! bookkeeping, `attach_published_tracks_to_peer`'s idempotency, and the
//! new-peer hook wired into `connection::create_pc`. The bookkeeping tests
//! use `MockSignaler`. The renegotiation tests connect two local peers and
//! send RTP through the same transport and track callback used by the app.

use super::make_transport;
use mistlib_core::{
    signaling::{MessageContent, Signaler, SignalingHandler},
    types::NodeId,
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use webrtc::api::media_engine::MIME_TYPE_H264;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

fn make_track(id: &str) -> Arc<TrackLocalStaticRTP> {
    Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_H264.to_owned(),
            ..Default::default()
        },
        id.to_string(),
        "stream".to_string(),
    ))
}

#[tokio::test]
async fn publish_local_track_records_state_with_no_peers_connected() {
    let t = make_transport();
    let track = make_track("video");

    t.publish_local_track(track.clone())
        .await
        .expect("publishing with no peers should succeed trivially");

    assert!(t.published_tracks.read().unwrap().contains_key("video"));
}

#[tokio::test]
async fn unpublish_local_track_with_no_peers_clears_state() {
    let t = make_transport();
    let track = make_track("video");

    t.publish_local_track(track.clone()).await.unwrap();
    t.unpublish_local_track(track.clone())
        .await
        .expect("unpublishing with no peers should succeed trivially");

    assert!(!t.published_tracks.read().unwrap().contains_key("video"));
}

#[tokio::test]
async fn create_pc_attaches_already_published_tracks_to_a_new_peer() {
    // The new-peer hook (mirroring mistlib-wasm's `create_pc`): a track
    // published *before* a peer connection exists must still end up attached
    // to it automatically, with no separate app-level call needed.
    let t = make_transport();
    let track = make_track("video");
    t.publish_local_track(track).await.unwrap();

    let node = NodeId("late-joiner".to_string());
    t.create_pc(node.clone())
        .await
        .expect("create_pc should succeed");

    let senders = t.published_senders.read().await;
    let peer_senders = senders
        .get(&node)
        .expect("create_pc should have attached published tracks for this node");
    assert!(
        peer_senders.contains_key("video"),
        "published track should be attached to the new peer without any extra app call"
    );
}

#[tokio::test]
async fn create_pc_does_not_touch_published_senders_when_nothing_is_published() {
    let t = make_transport();
    let node = NodeId("peer".to_string());
    t.create_pc(node.clone())
        .await
        .expect("create_pc should succeed");

    assert!(
        !t.published_senders.read().await.contains_key(&node),
        "no bookkeeping entry should be created when there is nothing to attach"
    );
}

#[tokio::test]
async fn attach_published_tracks_to_peer_is_idempotent() {
    let t = make_transport();
    let track = make_track("video");
    {
        let mut lock = t.published_tracks.write().unwrap();
        lock.insert("video".to_string(), track);
    }

    let node = NodeId("peer".to_string());
    let peer = t
        .create_pc(node.clone())
        .await
        .expect("create_pc should succeed");

    // create_pc's own new-peer hook already attached it once; calling again
    // directly must be a no-op (already attached), not a duplicate sender.
    let changed = t
        .attach_published_tracks_to_peer(&node, &peer)
        .await
        .expect("attach should not fail");
    assert!(
        !changed,
        "re-attaching an already-attached track should report no change"
    );

    let senders = t.published_senders.read().await;
    assert_eq!(senders.get(&node).map(|m| m.len()), Some(1));
}

#[tokio::test]
async fn create_pc_clears_stale_published_senders_on_reconnect() {
    // `create_pc` always builds a brand-new `RTCPeerConnection`, so any
    // sender bookkeeping recorded against this NodeId from a *previous*
    // connection (which is being replaced) is stale and must not survive --
    // otherwise `attach_published_tracks_to_peer` would wrongly skip
    // re-attaching a still-published track to the new connection, or leave a
    // now-irrelevant track id lying around for one that was unpublished in
    // between.
    let t = make_transport();
    let node = NodeId("reconnecting-peer".to_string());

    t.publish_local_track(make_track("a")).await.unwrap();
    t.create_pc(node.clone())
        .await
        .expect("first create_pc should succeed");
    assert!(t
        .published_senders
        .read()
        .await
        .get(&node)
        .is_some_and(|m| m.contains_key("a")));

    // Simulate a reconnect where "a" is no longer published but "b" is.
    t.unpublish_local_track(make_track("a")).await.unwrap();
    t.publish_local_track(make_track("b")).await.unwrap();

    t.create_pc(node.clone())
        .await
        .expect("second create_pc (reconnect) should succeed");

    let senders = t.published_senders.read().await;
    let peer_senders = senders
        .get(&node)
        .expect("reconnect should re-populate senders");
    assert!(
        !peer_senders.contains_key("a"),
        "stale sender for an unpublished track must not survive a reconnect"
    );
    assert!(
        peer_senders.contains_key("b"),
        "currently-published track must be attached to the replacement connection"
    );
}

#[tokio::test]
async fn unpublish_local_track_removes_bookkeeping_for_attached_peers() {
    // The peer here was never `connect()`-ed (no ICE offer/answer round
    // trip), so the renegotiation `unpublish_local_track` attempts afterward
    // has no valid connection state to renegotiate against and is rejected
    // by `can_send_offer` -- expected without a real second peer (see the
    // module doc comment). What this test checks is that the
    // published-track bookkeeping is already cleared by the time that
    // happens, matching mistlib-wasm's `unpublish_local_track` (which also
    // mutates its maps before attempting renegotiation).
    let t = make_transport();
    let track = make_track("video");
    t.publish_local_track(track.clone()).await.unwrap();

    let node = add_peer(&t, "peer").await;
    assert!(has_sender(&t, &node, "video").await);

    let _ = t.unpublish_local_track(track).await;

    assert!(!t.published_tracks.read().unwrap().contains_key("video"));
    assert!(t
        .published_senders
        .read()
        .await
        .get(&node)
        .is_none_or(|m| !m.contains_key("video")));
}

#[tokio::test]
async fn has_published_tracks_reflects_current_publish_state() {
    let t = make_transport();
    let node = NodeId("peer".to_string());
    assert!(!t.has_published_tracks_for(&node));

    let track = make_track("video");
    t.publish_local_track(track.clone()).await.unwrap();
    assert!(t.has_published_tracks_for(&node));

    t.unpublish_local_track(track).await.unwrap();
    assert!(!t.has_published_tracks_for(&node));
}

fn ids(names: &[&str]) -> Option<Vec<NodeId>> {
    Some(names.iter().map(|n| NodeId(n.to_string())).collect())
}

async fn has_sender(t: &super::WebRtcTransport, node: &NodeId, track: &str) -> bool {
    t.published_senders
        .read()
        .await
        .get(node)
        .is_some_and(|m| m.contains_key(track))
}

/// A connected-peer stand-in: a real `RTCPeerConnection` registered in `peers`
/// (no ICE), so `set_local_track_audience` sees it.
async fn add_peer(t: &super::WebRtcTransport, name: &str) -> NodeId {
    let node = NodeId(name.to_string());
    let peer = t.create_pc(node.clone()).await.expect("create_pc");
    t.peers.write().await.insert(node.clone(), peer);
    node
}

#[tokio::test]
async fn audience_excludes_a_connected_peer() {
    let t = make_transport();
    let inside = add_peer(&t, "inside").await;
    let outside = add_peer(&t, "outside").await;
    let track = make_track("voice");

    t.register_local_track(track.clone()).await.unwrap();
    t.set_local_track_audience("voice", ids(&["inside"]))
        .await
        .unwrap();
    t.publish_local_track(track).await.unwrap();

    assert!(has_sender(&t, &inside, "voice").await);
    assert!(!has_sender(&t, &outside, "voice").await);
}

#[tokio::test]
async fn audience_excludes_a_peer_that_connects_later() {
    let t = make_transport();
    let track = make_track("voice");
    t.register_local_track(track.clone()).await.unwrap();
    t.set_local_track_audience("voice", ids(&["member"]))
        .await
        .unwrap();
    t.publish_local_track(track).await.unwrap();

    let stranger = NodeId("stranger".to_string());
    let peer = t.create_pc(stranger.clone()).await.unwrap();
    assert!(!has_sender(&t, &stranger, "voice").await);
    assert!(!t.has_published_tracks_for(&stranger));
    assert!(!t
        .attach_published_tracks_to_peer(&stranger, &peer)
        .await
        .unwrap());

    let member = NodeId("member".to_string());
    t.create_pc(member.clone()).await.unwrap();
    assert!(has_sender(&t, &member, "voice").await);
    assert!(t.has_published_tracks_for(&member));
}

#[tokio::test]
async fn widening_the_audience_attaches_and_narrowing_detaches() {
    let t = make_transport();
    let a = add_peer(&t, "a").await;
    let b = add_peer(&t, "b").await;
    let track = make_track("voice");
    t.register_local_track(track.clone()).await.unwrap();
    t.set_local_track_audience("voice", ids(&["a"]))
        .await
        .unwrap();
    t.publish_local_track(track).await.unwrap();
    assert!(has_sender(&t, &a, "voice").await);
    assert!(!has_sender(&t, &b, "voice").await);

    t.set_local_track_audience("voice", ids(&["a", "b"]))
        .await
        .unwrap();
    assert!(has_sender(&t, &a, "voice").await);
    assert!(has_sender(&t, &b, "voice").await);

    t.set_local_track_audience("voice", ids(&["b"]))
        .await
        .unwrap();
    assert!(!has_sender(&t, &a, "voice").await);
    assert!(has_sender(&t, &b, "voice").await);
    assert!(
        t.peers.read().await[&a]
            .needs_track_reconcile
            .load(std::sync::atomic::Ordering::SeqCst),
        "the detach must be flagged for renegotiation"
    );

    t.set_local_track_audience("voice", ids(&[])).await.unwrap();
    assert!(!has_sender(&t, &a, "voice").await);
    assert!(!has_sender(&t, &b, "voice").await);
    assert!(t.published_tracks.read().unwrap().contains_key("voice"));
}

#[tokio::test]
async fn null_audience_restores_everyone() {
    let t = make_transport();
    let a = add_peer(&t, "a").await;
    let b = add_peer(&t, "b").await;
    let track = make_track("voice");
    t.register_local_track(track.clone()).await.unwrap();
    t.set_local_track_audience("voice", ids(&[])).await.unwrap();
    t.publish_local_track(track).await.unwrap();
    assert!(!has_sender(&t, &a, "voice").await);
    assert!(!has_sender(&t, &b, "voice").await);

    t.set_local_track_audience("voice", None).await.unwrap();
    assert!(has_sender(&t, &a, "voice").await);
    assert!(has_sender(&t, &b, "voice").await);
}

#[tokio::test]
async fn audience_set_after_publish_applies_and_republish_keeps_it() {
    let t = make_transport();
    let a = add_peer(&t, "a").await;
    let b = add_peer(&t, "b").await;
    let track = make_track("voice");
    t.publish_local_track(track.clone()).await.unwrap();
    assert!(has_sender(&t, &a, "voice").await);
    assert!(has_sender(&t, &b, "voice").await);

    t.set_local_track_audience("voice", ids(&["a"]))
        .await
        .unwrap();
    assert!(has_sender(&t, &a, "voice").await);
    assert!(!has_sender(&t, &b, "voice").await);

    t.publish_local_track(make_track("voice")).await.unwrap();
    assert!(has_sender(&t, &a, "voice").await);
    assert!(!has_sender(&t, &b, "voice").await);
}

#[tokio::test]
async fn remove_local_track_clears_the_audience_and_unknown_ids_error() {
    let t = make_transport();
    let a = add_peer(&t, "a").await;
    let track = make_track("voice");
    t.register_local_track(track.clone()).await.unwrap();
    t.set_local_track_audience("voice", ids(&[])).await.unwrap();
    t.publish_local_track(track.clone()).await.unwrap();
    assert!(!has_sender(&t, &a, "voice").await);

    t.remove_local_track("voice").await.unwrap();
    assert!(!t.published_tracks.read().unwrap().contains_key("voice"));
    assert!(t.set_local_track_audience("voice", None).await.is_err());
    assert!(t.remove_local_track("voice").await.is_err());

    t.publish_local_track(track).await.unwrap();
    assert!(
        has_sender(&t, &a, "voice").await,
        "a re-published track starts with the default audience"
    );
}

#[tokio::test]
async fn set_audience_on_an_unknown_track_errors() {
    let t = make_transport();
    assert!(t.set_local_track_audience("nope", None).await.is_err());
}

#[tokio::test]
async fn a_detached_peer_can_be_attached_again() {
    // webrtc-rs cannot revive a sender stopped by `remove_track`; the attach
    // path must still succeed (fresh transceiver) when the audience flips back.
    let t = make_transport();
    let a = add_peer(&t, "a").await;
    t.publish_local_track(make_track("voice")).await.unwrap();
    for _ in 0..2 {
        t.set_local_track_audience("voice", ids(&[])).await.unwrap();
        assert!(!has_sender(&t, &a, "voice").await);
        t.set_local_track_audience("voice", None).await.unwrap();
        assert!(has_sender(&t, &a, "voice").await);
    }
}

#[tokio::test]
async fn audience_change_before_the_peer_is_registered_is_caught_up() {
    // `create_pc` attaches under the audience of that moment; the peer only
    // becomes visible in `peers` later. A change in between must still win.
    let t = make_transport();
    t.publish_local_track(make_track("voice")).await.unwrap();

    // Removed while unregistered: attached by create_pc, then excluded.
    let removed = NodeId("removed".to_string());
    let peer = t.create_pc(removed.clone()).await.unwrap();
    assert!(has_sender(&t, &removed, "voice").await);
    t.set_local_track_audience("voice", ids(&["someone-else"]))
        .await
        .unwrap();
    assert!(
        has_sender(&t, &removed, "voice").await,
        "not yet registered, so the audience change cannot see it"
    );
    t.peers.write().await.insert(removed.clone(), peer.clone());
    t.resync_registered_peer(&removed, &peer).await;
    assert!(!has_sender(&t, &removed, "voice").await);

    // Added while unregistered: skipped by create_pc, then included.
    let added = NodeId("added".to_string());
    let peer = t.create_pc(added.clone()).await.unwrap();
    assert!(!has_sender(&t, &added, "voice").await);
    t.set_local_track_audience("voice", ids(&["someone-else", "added"]))
        .await
        .unwrap();
    assert!(!has_sender(&t, &added, "voice").await);
    t.peers.write().await.insert(added.clone(), peer.clone());
    t.resync_registered_peer(&added, &peer).await;
    assert!(has_sender(&t, &added, "voice").await);

    // Already in sync: a no-op.
    t.resync_registered_peer(&added, &peer).await;
    assert!(has_sender(&t, &added, "voice").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn published_webrtc_video_surfaces_pli_and_fir() {
    use super::disconnect::{make_connected_pair, wait_for_state};
    use mistlib_core::{transport::Transport, types::ConnectionState};
    use rtcp::payload_feedbacks::full_intra_request::{FirEntry, FullIntraRequest};
    use rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
    use rtcp::{receiver_report::ReceiverReport, reception_report::ReceptionReport};
    use std::time::Duration;
    use webrtc::track::track_local::TrackLocalWriter;

    let _handlers = crate::transports::media_packet::FEEDBACK_TEST.lock().await;
    let (publisher, viewer, publisher_id, viewer_id) = make_connected_pair();
    publisher.set_ice_servers(vec![]);
    viewer.set_ice_servers(vec![]);
    let video = make_track("published-video");
    let other = make_track("other-video");
    let (tx, mut incoming) = tokio::sync::mpsc::unbounded_channel();
    viewer.set_media_track_handler(tx);
    publisher.publish_local_track(video.clone()).await.unwrap();
    publisher.publish_local_track(other.clone()).await.unwrap();
    publisher.connect(&viewer_id).await.unwrap();
    assert!(wait_for_state(&publisher, &viewer_id, ConnectionState::Connected, 10_000).await);
    let timeout = Duration::from_secs(10);
    let (event, other_event) = tokio::time::timeout(timeout, async {
        let mut events = std::collections::HashMap::new();
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        let mut seq = 0u16;
        loop {
            tokio::select! {
                event = incoming.recv() => {
                    let event = event.unwrap();
                    events.insert(event.track.id(), event);
                    if events.len() == 2 {
                        break (events.remove("published-video").unwrap(), events.remove("other-video").unwrap());
                    }
                },
                _ = tick.tick() => {
                    for track in [&video, &other] {
                        track.write_rtp(&rtp::packet::Packet {
                        header: rtp::header::Header { version: 2, marker: true, sequence_number: seq,
                            timestamp: u32::from(seq) * 1800, ..Default::default() },
                        payload: bytes::Bytes::from_static(&[0x65, 0x88]),
                        }).await.unwrap();
                    }
                    seq += 1;
                }
            }
        }
    }).await.unwrap();
    let (tx, mut feedback) = tokio::sync::mpsc::channel(8);
    crate::register_media_feedback_handler(tx);
    assert!(viewer
        .request_keyframe(&publisher_id, "missing")
        .await
        .is_err());
    viewer
        .request_keyframe(&publisher_id, "published-video")
        .await
        .unwrap();
    let expected = crate::MediaFeedbackEvent::KeyframeRequest {
        room_id: publisher.get_room_id(),
        remote_id: viewer_id.clone(),
        track_id: "published-video".into(),
        publication: None,
    };
    assert_eq!(
        tokio::time::timeout(timeout, feedback.recv())
            .await
            .unwrap(),
        Some(expected.clone())
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let other_report = || {
        Box::new(ReceiverReport {
            reports: vec![ReceptionReport {
                ssrc: other_event.track.ssrc(),
                ..Default::default()
            }],
            ..Default::default()
        })
    };
    event
        .pc
        .write_rtcp(&[
            Box::new(PictureLossIndication {
                sender_ssrc: 0,
                media_ssrc: event.track.ssrc(),
            }),
            other_report(),
        ])
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(timeout, feedback.recv())
            .await
            .unwrap(),
        Some(expected.clone())
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), feedback.recv())
            .await
            .is_err()
    );
    event
        .pc
        .write_rtcp(&[
            Box::new(FullIntraRequest {
                sender_ssrc: 0,
                media_ssrc: 0,
                fir: vec![FirEntry {
                    ssrc: event.track.ssrc(),
                    sequence_number: 1,
                }],
            }),
            other_report(),
        ])
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(timeout, feedback.recv())
            .await
            .unwrap(),
        Some(expected)
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), feedback.recv())
            .await
            .is_err()
    );
    publisher.disconnect(&viewer_id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renegotiated_tracks_reach_initial_offerer() {
    receive_renegotiated_tracks(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renegotiated_tracks_reach_initial_answerer() {
    receive_renegotiated_tracks(false).await;
}

async fn receive_renegotiated_tracks(receiver_offers_first: bool) {
    use super::disconnect::{make_connected_pair, wait_for_state};
    use bytes::Bytes;
    use mistlib_core::{transport::Transport, types::ConnectionState};
    use std::time::Duration;
    use webrtc::api::media_engine::MIME_TYPE_OPUS;
    use webrtc::track::track_local::TrackLocalWriter;

    let (initiator, responder, initiator_id, responder_id) = make_connected_pair();
    initiator.set_ice_servers(vec![]);
    responder.set_ice_servers(vec![]);
    let (receiver, publisher, receiver_id, publisher_id) = if receiver_offers_first {
        (&initiator, &responder, &initiator_id, &responder_id)
    } else {
        (&responder, &initiator, &responder_id, &initiator_id)
    };
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    receiver.set_media_track_handler(tx);
    initiator.connect(&responder_id).await.unwrap();
    assert!(wait_for_state(publisher, receiver_id, ConnectionState::Connected, 10_000).await);
    assert!(wait_for_state(receiver, publisher_id, ConnectionState::Connected, 10_000).await);

    let peer = publisher.peers.read().await[receiver_id].clone();
    let initial = peer.pc.current_local_description().await.unwrap();
    assert_eq!(
        initial.sdp.lines().filter(|l| l.starts_with("m=")).count(),
        1
    );
    assert!(initial.sdp.contains("m=application "));

    let video = make_track("video");
    let audio = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            channels: 2,
            ..Default::default()
        },
        "audio".to_owned(),
        "stream".to_owned(),
    ));
    peer.pc.add_track(audio.clone()).await.unwrap();
    peer.pc.add_track(video.clone()).await.unwrap();
    publisher.send_offer(receiver_id, &peer).await.unwrap();
    let offer = peer.pc.local_description().await.unwrap();
    assert!(offer.sdp.lines().any(|line| line == "a=group:BUNDLE 0 1 2"));

    // on_track is dispatched on the first RTP packet for each receiver.
    let mut codecs = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    let mut sequence_number = 0u16;
    tokio::time::timeout(Duration::from_secs(10), async {
        while codecs.len() < 2 {
            tokio::select! {
                event = events.recv() => {
                    let event = event.expect("media channel closed");
                    assert_eq!(&event.remote_id, publisher_id);
                    codecs.push(event.track.codec().capability.mime_type);
                }
                _ = tick.tick() => {
                    for (track, step, payload) in [
                        (&video, 1800, &[0x65, 0x88][..]),
                        (&audio, 960, &[0xf8, 0xff, 0xfe][..]),
                    ] {
                        track.write_rtp(&rtp::packet::Packet {
                            header: rtp::header::Header {
                                version: 2,
                                marker: true,
                                sequence_number,
                                timestamp: u32::from(sequence_number) * step,
                                ..Default::default()
                            },
                            payload: Bytes::from_static(payload),
                        }).await.unwrap();
                    }
                    sequence_number += 1;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out receiving H264 and Opus; got {codecs:?}"));
    codecs.sort();
    assert_eq!(codecs, [MIME_TYPE_OPUS, MIME_TYPE_H264]);

    // webrtc-rs accepts a role change on an established transport; Chrome
    // checks the answer before it sends any RTP. The first answer is active,
    // so the original offerer must keep its passive role on every bundled MID.
    let expected_setup = if receiver_offers_first {
        "a=setup:passive"
    } else {
        "a=setup:active"
    };
    let answer = peer.pc.current_remote_description().await.unwrap();
    let setup: Vec<_> = answer
        .sdp
        .lines()
        .filter(|l| l.starts_with("a=setup:"))
        .collect();
    assert_eq!(setup, [expected_setup; 3]);
    if receiver_offers_first {
        let receiver_peer = receiver.peers.read().await[publisher_id].clone();
        let local_answer = receiver_peer.pc.local_description().await.unwrap();
        let media_setup: Vec<_> = local_answer
            .sdp
            .split("\nm=")
            .skip(1)
            .map(|section| section.lines().find(|line| line.starts_with("a=setup:")))
            .collect();
        assert_eq!(media_setup, [Some("a=setup:passive"); 3]);
    }
    initiator.disconnect(&responder_id).await.unwrap();
}

struct Network(std::sync::Mutex<HashMap<NodeId, mpsc::UnboundedSender<MessageContent>>>);

#[async_trait::async_trait]
impl Signaler for Network {
    async fn send_signaling(
        &self,
        to: &NodeId,
        message: MessageContent,
    ) -> mistlib_core::error::Result<()> {
        if let Some(tx) = self.0.lock().unwrap().get(to) {
            let _ = tx.send(message);
        }
        Ok(())
    }

    async fn close(&self) -> mistlib_core::error::Result<()> {
        Ok(())
    }
}

fn join(
    network: &Arc<Network>,
    name: &str,
) -> (
    NodeId,
    Arc<super::WebRtcTransport>,
    mpsc::UnboundedReceiver<super::MediaTrackEvent>,
) {
    let id = NodeId(name.into());
    let transport = Arc::new(super::WebRtcTransport::new(network.clone(), id.clone()));
    transport.set_ice_servers(vec![]);
    transport.set_room_id("media-room".into());
    let (media_tx, media_rx) = mpsc::unbounded_channel();
    transport.set_media_track_handler(media_tx);
    let (tx, mut rx) = mpsc::unbounded_channel();
    network.0.lock().unwrap().insert(id.clone(), tx);
    let route = transport.clone();
    tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            let _ = route.handle_message(message).await;
        }
    });
    (id, transport, media_rx)
}

/// Writes `payload` to the currently published track until the task is aborted.
fn keep_writing(track: Arc<TrackLocalStaticRTP>, payload: u8) -> tokio::task::JoinHandle<()> {
    use webrtc::track::track_local::TrackLocalWriter;
    tokio::spawn(async move {
        for sequence_number in 0u16.. {
            let packet = rtp::packet::Packet {
                header: rtp::header::Header {
                    version: 2,
                    marker: true,
                    sequence_number,
                    timestamp: u32::from(sequence_number) * 1800,
                    ..Default::default()
                },
                payload: vec![0x65, payload].into(),
            };
            let _ = track.write_rtp(&packet).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
}

async fn next_track(
    events: &mut mpsc::UnboundedReceiver<super::MediaTrackEvent>,
    id: &str,
) -> Arc<webrtc::track::track_remote::TrackRemote> {
    let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
        .await
        .expect("timed out waiting for a remote track")
        .unwrap();
    assert_eq!(event.room_id, "media-room");
    assert_eq!(event.remote_id.0, "publisher");
    assert_eq!(event.track_id, id);
    event.track
}

async fn expect_payload(track: &webrtc::track::track_remote::TrackRemote, payload: u8) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while track.read_rtp().await.unwrap().0.payload[..] != [0x65, payload] {}
    })
    .await
    .unwrap_or_else(|_| panic!("no RTP with payload {payload}"));
}

async fn expect_end(track: &webrtc::track::track_remote::TrackRemote) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while track.read_rtp().await.is_ok() {}
    })
    .await
    .expect("remote track did not end");
}

/// Native counterpart of mistlib-wasm's `media_tests`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn logical_tracks_reach_every_peer_after_renegotiation_and_reconnect() {
    use super::disconnect::wait_for_state;
    use mistlib_core::{transport::Transport, types::ConnectionState::Connected};

    const CAMERA: &str = "メイン camera:1";
    let network = Arc::new(Network(Default::default()));
    let (p, publisher, _) = join(&network, "publisher");
    let (a, viewer_a, mut events_a) = join(&network, "a");
    let (b, viewer_b, mut events_b) = join(&network, "b");
    publisher.connect(&a).await.unwrap();
    assert!(wait_for_state(&publisher, &a, Connected, 10_000).await);
    assert!(wait_for_state(&viewer_a, &p, Connected, 10_000).await);

    // One viewer is connected before the track is published, one joins later.
    let track = make_track(CAMERA);
    publisher.publish_local_track(track.clone()).await.unwrap();
    let writer = keep_writing(track, 1);
    let remote_a = next_track(&mut events_a, CAMERA).await;
    expect_payload(&remote_a, 1).await;
    viewer_b.connect(&p).await.unwrap();
    assert!(wait_for_state(&viewer_b, &p, Connected, 10_000).await);
    let remote_b = next_track(&mut events_b, CAMERA).await;
    expect_payload(&remote_b, 1).await;

    // Replacing the source keeps the remote tracks.
    let replacement = make_track(CAMERA);
    publisher
        .register_local_track(replacement.clone())
        .await
        .unwrap();
    writer.abort();
    let writer = keep_writing(replacement.clone(), 2);
    expect_payload(&remote_a, 2).await;
    expect_payload(&remote_b, 2).await;
    assert!(events_a.try_recv().is_err() && events_b.try_recv().is_err());

    // A reconnected viewer gets the track again.
    publisher.disconnect(&a).await.unwrap();
    viewer_a.disconnect(&p).await.unwrap();
    expect_end(&remote_a).await;
    viewer_a.connect(&p).await.unwrap();
    let remote_a = next_track(&mut events_a, CAMERA).await;
    expect_payload(&remote_a, 2).await;

    publisher
        .unpublish_local_track(replacement.clone())
        .await
        .unwrap();
    expect_end(&remote_a).await;
    expect_end(&remote_b).await;

    // Publishing again under the same id starts a new remote track.
    publisher.publish_local_track(replacement).await.unwrap();
    for events in [&mut events_a, &mut events_b] {
        let remote = next_track(events, CAMERA).await;
        expect_payload(&remote, 2).await;
    }
    writer.abort();
    publisher.disconnect(&a).await.unwrap();
    publisher.disconnect(&b).await.unwrap();
}

#[tokio::test]
async fn rejects_unusable_ids_and_a_kind_change_while_published() {
    let t = make_transport();
    for id in ["", "a\r\na=inactive"] {
        assert!(t.publish_local_track(make_track(id)).await.is_err());
        assert!(t.register_local_track(make_track(id)).await.is_err());
    }
    let video = make_track("media");
    t.publish_local_track(video.clone()).await.unwrap();
    let audio = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: webrtc::api::media_engine::MIME_TYPE_OPUS.to_owned(),
            ..Default::default()
        },
        "media".into(),
        "stream".into(),
    ));
    assert!(t.register_local_track(audio.clone()).await.is_err());
    assert!(t.publish_local_track(audio.clone()).await.is_err());
    t.unpublish_local_track(video).await.unwrap();
    t.publish_local_track(audio).await.unwrap();
}
