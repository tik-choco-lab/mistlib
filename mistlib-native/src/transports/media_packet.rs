//! RTP media carried outside WebRTC (SPEC-25 KR 2.5).
//!
//! Peers carried by the ICE+QUIC link (`webrtc.iceQuic`, on by default) have no
//! WebRTC media tracks. Their media travels as marshaled RTP packets in QUIC
//! DATAGRAMs: the sender writes through [`crate::write_local_rtp`] (which also
//! writes to the WebRTC track, so WebRTC peers keep receiving it), and the
//! receiver gets one [`MediaPacketEvent`] per packet through
//! [`crate::register_media_packet_handler`]. WebRTC peers keep delivering
//! [`crate::MediaTrackEvent`] as before.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mistlib_core::types::NodeId;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// Conservative packetizer budget, including the RTP header, for the fixed 1200-byte iq1 MTU.
pub const ICE_QUIC_SINGLE_DATAGRAM_RTP_HINT: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaFeedbackEvent {
    /// A viewer requested a fresh keyframe for this local publication.
    KeyframeRequest {
        room_id: String,
        remote_id: NodeId,
        track_id: String,
        /// iq1 publication number; None for WebRTC.
        publication: Option<u32>,
    },
}

/// A remote iq1 publication ended or its link closed. Not ordered with RTP
/// events; ignore queued RTP for ended publications. Notifications can be
/// dropped when the handler queue is full; use an inactivity timeout too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaTrackEnded {
    pub room_id: String,
    pub remote_id: NodeId,
    pub track_id: String,
    pub publication: u32,
}

pub(crate) static FEEDBACK: std::sync::LazyLock<
    tokio::sync::watch::Sender<Option<mpsc::Sender<MediaFeedbackEvent>>>,
> = std::sync::LazyLock::new(|| tokio::sync::watch::channel(None).0);
#[cfg(test)]
pub(crate) static FEEDBACK_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) static ENDED: Mutex<Option<mpsc::Sender<MediaTrackEnded>>> = Mutex::new(None);
pub(crate) static FEEDBACK_DROPS: AtomicU64 = AtomicU64::new(0);
pub(crate) static ENDED_DROPS: AtomicU64 = AtomicU64::new(0);

const COALESCE: Duration = Duration::from_millis(250);
const MAX_FEEDBACK_KEYS: usize = 4096;
type FeedbackKey = (String, NodeId, String);

#[derive(Default)]
struct FeedbackLimiter {
    keys: HashMap<FeedbackKey, Instant>,
    order: VecDeque<FeedbackKey>,
}

impl FeedbackLimiter {
    fn admit(&mut self, key: FeedbackKey, now: Instant) -> bool {
        while let Some(oldest) = self.order.front() {
            if now.duration_since(self.keys[oldest]) < COALESCE {
                break;
            }
            self.keys.remove(oldest);
            self.order.pop_front();
        }
        // Never evict a live key: doing so would let it bypass coalescing.
        if self.keys.contains_key(&key) || self.keys.len() >= MAX_FEEDBACK_KEYS {
            return false;
        }
        self.order.push_back(key.clone());
        self.keys.insert(key, now);
        true
    }
}

pub(crate) fn keyframe_requested(
    room_id: &str,
    remote_id: &NodeId,
    track_id: &str,
    publication: Option<u32>,
) {
    static LIMITER: std::sync::LazyLock<Mutex<FeedbackLimiter>> =
        std::sync::LazyLock::new(|| Mutex::new(FeedbackLimiter::default()));
    static LAST_WARN: Mutex<Option<Instant>> = Mutex::new(None);
    if let Some(tx) = FEEDBACK.borrow().as_ref() {
        let mut limiter = LIMITER.lock().unwrap();
        if !limiter.admit(
            (room_id.into(), remote_id.clone(), track_id.into()),
            Instant::now(),
        ) {
            return;
        }
        // Keep admission and delivery together so concurrent requests cannot reorder them.
        if let Err(mpsc::error::TrySendError::Full(_)) =
            tx.try_send(MediaFeedbackEvent::KeyframeRequest {
                room_id: room_id.into(),
                remote_id: remote_id.clone(),
                track_id: track_id.into(),
                publication,
            })
        {
            record_notification_drop(&FEEDBACK_DROPS, &LAST_WARN, "media feedback");
        }
    }
}

pub(crate) fn track_ended(room_id: &str, remote_id: &NodeId, track_id: String, publication: u32) {
    static LAST_WARN: Mutex<Option<Instant>> = Mutex::new(None);
    if let Some(tx) = ENDED.lock().unwrap().as_ref() {
        if let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send(MediaTrackEnded {
            room_id: room_id.into(),
            remote_id: remote_id.clone(),
            track_id,
            publication,
        }) {
            record_notification_drop(&ENDED_DROPS, &LAST_WARN, "media track ended");
        }
    }
}

fn record_notification_drop(counter: &AtomicU64, last_warn: &Mutex<Option<Instant>>, queue: &str) {
    let dropped = counter.fetch_add(1, Ordering::Relaxed) + 1;
    let mut last = last_warn.lock().unwrap();
    if last.is_none_or(|time| time.elapsed() >= Duration::from_secs(5)) {
        *last = Some(Instant::now());
        tracing::warn!(
            queue,
            dropped,
            "Media notification queue full; event dropped"
        );
    }
}

pub(crate) static SEND_DROPS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn record_send_drop(
    room: &str,
    peer: &NodeId,
    track: &str,
    error: &dyn std::fmt::Display,
) {
    static LAST_WARN: Mutex<Option<Instant>> = Mutex::new(None);
    let dropped = SEND_DROPS.fetch_add(1, Ordering::Relaxed) + 1;
    let mut last = LAST_WARN.lock().unwrap();
    if last.is_none_or(|time| time.elapsed() >= Duration::from_secs(5)) {
        *last = Some(Instant::now());
        tracing::warn!(room, %peer, track, %error, dropped, "ICE+QUIC RTP send dropped");
    }
}

/// One RTP packet received from a peer over a non-WebRTC link. Key remote
/// tracks by (room_id, remote_id, track_id, publication). Packet and end
/// channels are separate and not mutually ordered. Ignore packets for ended
/// publications; reset state on link loss (numbers restart on a new link).
#[derive(Clone, Debug)]
pub struct MediaPacketEvent {
    pub room_id: String,
    pub remote_id: NodeId,
    /// The publisher's local track id (`TrackLocalStaticRTP::id`).
    pub track_id: String,
    /// Per-link publication number, never reused during that link's lifetime.
    pub publication: u32,
    pub stream_id: String,
    /// `"audio"` or `"video"`.
    pub kind: String,
    /// Codec MIME type, e.g. `"audio/opus"`.
    pub mime_type: String,
    pub clock_rate: u32,
    pub channels: u16,
    pub packet: webrtc::rtp::packet::Packet,
}

pub(crate) static GLOBAL_MEDIA_PACKET_TX: Mutex<Option<mpsc::UnboundedSender<MediaPacketEvent>>> =
    Mutex::new(None);

pub(crate) fn dispatch(event: MediaPacketEvent) {
    let tx = GLOBAL_MEDIA_PACKET_TX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(tx) = tx {
        let _ = tx.send(event);
    }
}

/// What a sender announces once per track and peer before its datagrams;
/// the receiver needs it to label packets of the announced track number.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TrackDescriptor {
    /// Per-peer track number carried in each media datagram.
    #[serde(default)]
    pub no: u32,
    pub id: String,
    pub stream_id: String,
    pub kind: String,
    pub mime_type: String,
    pub clock_rate: u32,
    pub channels: u16,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_limiter_bounds_keys_without_eviction_bypassing_coalescing() {
        let mut limiter = FeedbackLimiter::default();
        let now = Instant::now();
        let key = |n: usize| ("room".into(), NodeId("peer".into()), n.to_string());
        for n in 0..MAX_FEEDBACK_KEYS {
            assert!(limiter.admit(key(n), now));
        }
        assert!(!limiter.admit(key(0), now + COALESCE / 2));
        assert!(!limiter.admit(key(MAX_FEEDBACK_KEYS), now + COALESCE / 2));
        assert_eq!(limiter.keys.len(), MAX_FEEDBACK_KEYS);
        assert!(limiter.admit(key(0), now + COALESCE));
        assert!(limiter.admit(key(MAX_FEEDBACK_KEYS), now + COALESCE));
        assert_eq!(limiter.keys.len(), 2);
    }

    #[tokio::test]
    async fn notification_queues_drop_when_full_and_coalesce_feedback() {
        let _handlers = FEEDBACK_TEST.lock().await;
        let (feedback, mut requests) = mpsc::channel(1);
        let (ended, mut ends) = mpsc::channel(1);
        crate::register_media_feedback_handler(feedback);
        crate::register_media_track_ended_handler(ended);
        let remote = NodeId("bounded-notifications".into());
        let feedback_before = FEEDBACK_DROPS.load(Ordering::Relaxed);
        let ended_before = ENDED_DROPS.load(Ordering::Relaxed);
        keyframe_requested("room", &remote, "one", Some(1));
        keyframe_requested("room", &remote, "one", Some(1)); // coalesced
        keyframe_requested("room", &remote, "two", Some(2)); // full
        assert_eq!(FEEDBACK_DROPS.load(Ordering::Relaxed), feedback_before + 1);
        assert!(matches!(
            requests.try_recv(),
            Ok(MediaFeedbackEvent::KeyframeRequest {
                publication: Some(1),
                ..
            })
        ));
        keyframe_requested("room", &remote, "one", Some(1));
        assert!(requests.try_recv().is_err());
        track_ended("room", &remote, "one".into(), 1);
        track_ended("room", &remote, "two".into(), 2);
        assert_eq!(ENDED_DROPS.load(Ordering::Relaxed), ended_before + 1);
        assert_eq!(ends.try_recv().unwrap().publication, 1);
        assert!(ends.try_recv().is_err());
        FEEDBACK.send_replace(None);
        *ENDED.lock().unwrap() = None;
    }
}
