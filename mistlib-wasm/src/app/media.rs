use super::MEDIA_EVENT_CALLBACK;
use crate::transport::webrtc::{share_track, WasmWebRtcTransport};
use mistlib_core::types::NodeId;
use wasm_bindgen::prelude::*;
use web_sys::{MediaStream, MediaStreamTrack};

pub fn register_media_event_callback(callback: &js_sys::Function) {
    MEDIA_EVENT_CALLBACK.with(|cb| {
        *cb.borrow_mut() = Some(callback.clone());
    });
}

/// Reports a remote track to the host as
/// `callback(event, from, trackId, kind, track, stream, roomId)`.
pub fn emit_media_track_event(
    event_type: u32,
    from: NodeId,
    track_id: String,
    kind: String,
    track: MediaStreamTrack,
    stream: Option<MediaStream>,
    room_id: String,
) {
    let callback = MEDIA_EVENT_CALLBACK.with(|cb| cb.borrow().as_ref().cloned());
    if let Some(f) = callback {
        wasm_bindgen_futures::spawn_local(async move {
            let args = js_sys::Array::of5(
                &JsValue::from(event_type),
                &JsValue::from_str(&from.0),
                &JsValue::from_str(&track_id),
                &JsValue::from_str(&kind),
                &track,
            );
            args.push(&stream.map_or(JsValue::UNDEFINED, JsValue::from));
            args.push(&JsValue::from_str(&room_id));
            let _ = f.apply(&JsValue::NULL, &args);
        });
    }
}

// Local media tracks are roomless: registering/publishing one applies to
// every joined session's WebRTC transport, so a track is visible to peers in
// every room (multi-room contract point 11). This is structurally
// straightforward here because each `WasmWebRtcTransport` method is already
// self-contained per-transport (its own `local_tracks`/`peer_senders` maps),
// so looping over all session transports needed no changes to that type.

pub fn register_local_track(track_id: String, track: MediaStreamTrack) -> Result<(), JsValue> {
    let transports = crate::app::all_session_webrtc_transports();
    if transports.is_empty() {
        return Err(JsValue::from_str("WebRTC transport is not initialized"));
    }
    for webrtc in transports {
        webrtc
            .register_local_track(track_id.clone(), share_track(&track))
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
    }
    Ok(())
}

pub fn get_local_track(track_id: String) -> Result<Option<MediaStreamTrack>, JsValue> {
    let transports = crate::app::all_session_webrtc_transports();
    let Some(first) = transports.first() else {
        return Err(JsValue::from_str("WebRTC transport is not initialized"));
    };
    Ok(first.get_local_track(&track_id))
}

pub fn set_local_track_enabled(track_id: String, enabled: bool) -> Result<(), JsValue> {
    let transports = crate::app::all_session_webrtc_transports();
    if transports.is_empty() {
        return Err(JsValue::from_str("WebRTC transport is not initialized"));
    }
    for webrtc in transports {
        webrtc
            .set_local_track_enabled(&track_id, enabled)
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
    }
    Ok(())
}

pub fn set_local_track_audience(
    track_id: String,
    nodes: Option<Vec<NodeId>>,
) -> Result<(), JsValue> {
    let transports = crate::app::all_session_webrtc_transports();
    if transports.is_empty() {
        return Err(JsValue::from_str("WebRTC transport is not initialized"));
    }
    for webrtc in transports {
        webrtc
            .set_local_track_audience(&track_id, nodes.clone())
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
    }
    Ok(())
}

pub fn set_local_track_encoding(
    track_id: String,
    max_bitrate_bps: Option<u32>,
    max_framerate: Option<f64>,
    degradation_preference: Option<String>,
) -> Result<(), JsValue> {
    let transports = crate::app::all_session_webrtc_transports();
    if transports.is_empty() {
        return Err(JsValue::from_str("WebRTC transport is not initialized"));
    }
    let encoding = crate::transport::webrtc::TrackEncoding {
        max_bitrate_bps,
        max_framerate,
        degradation_preference,
    };
    for webrtc in transports {
        webrtc
            .set_local_track_encoding(&track_id, encoding.clone())
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
    }
    Ok(())
}

/// Applies one change to every session at once, so later calls see it, then
/// renegotiates in the background. Fails only if no session knows the track:
/// rooms joined after the registration do not have it.
fn change_publication(
    track_id: &str,
    change: impl Fn(
        &WasmWebRtcTransport,
        &str,
    ) -> mistlib_core::error::Result<crate::transport::webrtc::ChangedPeers>,
) -> Result<(), JsValue> {
    let transports = crate::app::all_session_webrtc_transports();
    if transports.is_empty() {
        return Err(JsValue::from_str("WebRTC transport is not initialized"));
    }
    let mut applied = false;
    for webrtc in transports {
        if let Ok(changed) = change(&webrtc, track_id) {
            applied = true;
            wasm_bindgen_futures::spawn_local(async move {
                webrtc.renegotiate_changed_peers(changed).await;
            });
        }
    }
    if applied {
        Ok(())
    } else {
        Err(JsValue::from_str(&format!(
            "Unknown local track: {track_id}"
        )))
    }
}

pub fn publish_local_track(track_id: String) -> Result<(), JsValue> {
    change_publication(&track_id, WasmWebRtcTransport::start_publishing)
}

pub fn unpublish_local_track(track_id: String) -> Result<(), JsValue> {
    stop_publication(&track_id, WasmWebRtcTransport::stop_publishing)
}

pub fn remove_local_track(track_id: String) -> Result<(), JsValue> {
    stop_publication(&track_id, WasmWebRtcTransport::forget_local_track)
}

/// Stopping stays idempotent for hosts: cleanup code may run twice.
fn stop_publication(
    track_id: &str,
    stop: impl Fn(
        &WasmWebRtcTransport,
        &str,
    ) -> mistlib_core::error::Result<crate::transport::webrtc::ChangedPeers>,
) -> Result<(), JsValue> {
    if crate::app::all_session_webrtc_transports().is_empty() {
        return Err(JsValue::from_str("WebRTC transport is not initialized"));
    }
    if change_publication(track_id, stop).is_err() {
        tracing::warn!("Ignoring stop of unknown local track {track_id}");
    }
    Ok(())
}
