//! Application-chosen media track ids on the wire.
//!
//! A track's logical id travels as the track part of the SDP `msid`
//! (`a=msid:<stream id> <track id>`). webrtc-rs writes `TrackLocal::id()`
//! there by itself; a browser writes its own random `MediaStreamTrack.id`, so
//! mistlib-wasm replaces it in the SDP it signals. The stream id is never
//! touched, because browsers expose it as `MediaStream.id`.

use crate::error::{MistError, Result};
use std::borrow::Cow;

/// Marks a percent-encoded id. Ids that are safe in SDP are sent verbatim, so
/// peers that do not know this encoding still see them unchanged.
const ENCODED_PREFIX: &str = "mistid%";

/// Rejects ids that cannot identify a track in SDP on every platform.
pub fn validate(id: &str) -> Result<()> {
    if id.is_empty() || id.chars().any(char::is_control) {
        return Err(MistError::Internal(
            "Track id must not be empty or contain control characters".into(),
        ));
    }
    Ok(())
}

pub fn encode(id: &str) -> Cow<'_, str> {
    if id.bytes().all(|b| b.is_ascii_graphic()) && !id.starts_with(ENCODED_PREFIX) {
        return Cow::Borrowed(id);
    }
    let mut out = String::from(ENCODED_PREFIX);
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    Cow::Owned(out)
}

/// Inverse of [`encode`]. Anything that is not a valid encoding is returned as is.
pub fn decode(wire: &str) -> String {
    fn percent_decode(encoded: &str) -> Option<String> {
        let mut bytes = encoded.bytes();
        let mut out = Vec::with_capacity(encoded.len());
        while let Some(byte) = bytes.next() {
            if byte == b'%' {
                let high = (bytes.next()? as char).to_digit(16)?;
                let low = (bytes.next()? as char).to_digit(16)?;
                out.push((high * 16 + low) as u8);
            } else {
                out.push(byte);
            }
        }
        String::from_utf8(out).ok()
    }
    wire.strip_prefix(ENCODED_PREFIX)
        .and_then(percent_decode)
        .unwrap_or_else(|| wire.to_owned())
}

/// Encodes the track ids of `sdp`. `logical_id` gets an m-section's mid and its
/// current track id and returns the id to send instead, or `None` to keep it.
///
/// Sections that do not send lose their msid. Both media stacks keep it there
/// after an unpublish, and Chrome rejects a whole description ("Duplicate
/// a=msid lines") once the track is published again in another section.
pub fn rewrite_sdp(
    sdp: &str,
    mut logical_id: impl FnMut(Option<&str>, &str) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(sdp.len());
    for section in sections(sdp) {
        let mid = attribute(section, "a=mid:");
        let sending = section_sends(section);
        for line in section.split_inclusive('\n') {
            let content = line.trim_end_matches(['\r', '\n']);
            let Some(track_at) = track_id_offset(content) else {
                out.push_str(line);
                continue;
            };
            if !sending {
                continue;
            }
            match logical_id(mid, &content[track_at..]) {
                Some(id) => {
                    out.push_str(&content[..track_at]);
                    out.push_str(&encode(&id));
                    out.push_str(&line[content.len()..]);
                }
                None => out.push_str(line),
            }
        }
    }
    out
}

/// Where the track id starts in `a=msid:<stream> <track>`,
/// `a=ssrc:<ssrc> msid:<stream> <track>` or `a=ssrc:<ssrc> label:<track>`.
/// The last two are obsolete, but webrtc-rs and Chrome still write them.
fn track_id_offset(line: &str) -> Option<usize> {
    let value = if let Some(value) = line.strip_prefix("a=msid:") {
        value
    } else {
        let (_, attribute) = line.strip_prefix("a=ssrc:")?.split_once(' ')?;
        if let Some(track) = attribute.strip_prefix("label:") {
            return Some(line.len() - track.len());
        }
        attribute.strip_prefix("msid:")?
    };
    let (_, track) = value.split_once(' ')?;
    Some(line.len() - track.len())
}

/// The logical id a remote description gives the track of section `mid`.
pub fn from_sdp(sdp: &str, mid: &str) -> Option<String> {
    let section = media_section(sdp, mid)?;
    let (_, id) = attribute(section, "a=msid:")?.split_once(' ')?;
    (!id.is_empty()).then(|| decode(id))
}

/// Whether the author of `sdp` sends media in section `mid`. `false` once a
/// track is unpublished (`recvonly`/`inactive`) or its section is rejected.
pub fn is_sending(sdp: &str, mid: &str) -> bool {
    media_section(sdp, mid).is_some_and(section_sends)
}

fn section_sends(section: &str) -> bool {
    let has = |attribute: &str| section.lines().any(|line| line == attribute);
    let zero_port = section
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        == Some("0");
    // Firefox offers live sections with port 0 as bundle-only (RFC 8843).
    let rejected = zero_port && !has("a=bundle-only");
    !rejected && !has("a=recvonly") && !has("a=inactive")
}

/// The session part followed by one slice per m-section.
fn sections(sdp: &str) -> Vec<&str> {
    let mut starts: Vec<usize> = std::iter::once(0)
        .chain(sdp.match_indices("\nm=").map(|(at, _)| at + 1))
        .collect();
    starts.push(sdp.len());
    starts.windows(2).map(|w| &sdp[w[0]..w[1]]).collect()
}

fn media_section<'a>(sdp: &'a str, mid: &str) -> Option<&'a str> {
    sections(sdp)
        .into_iter()
        .find(|section| section.starts_with("m=") && attribute(section, "a=mid:") == Some(mid))
}

fn attribute<'a>(section: &'a str, prefix: &str) -> Option<&'a str> {
    section.lines().find_map(|line| line.strip_prefix(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDP: &str = "v=0\r\na=group:BUNDLE 0 1 2\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\na=sendrecv\r\na=msid:stream-a browser-a\r\na=ssrc:1 cname:x\r\na=ssrc:1 msid:stream-a browser-a\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=msid:stream-v browser-v\r\na=mid:1\r\na=sendonly\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:2\r\n";

    #[test]
    fn safe_ids_are_verbatim_and_every_other_id_round_trips() {
        for id in ["mic", "app-screen:0b1c/2", "100%", "{\"a\":1}"] {
            assert_eq!(encode(id), id);
            assert_eq!(decode(id), id);
        }
        for id in ["main camera", "カメラ 1", "mistid%41", " ", "a%20 b"] {
            let wire = encode(id);
            assert!(wire.bytes().all(|b| b.is_ascii_graphic()), "{wire}");
            assert_eq!(decode(&wire), id);
        }
        for malformed in ["mistid%%4", "mistid%%zz", "mistid%%FF"] {
            assert_eq!(decode(malformed), malformed);
        }
    }

    #[test]
    fn rejects_ids_that_would_break_sdp_lines() {
        assert!(validate("カメラ 1").is_ok());
        for id in ["", "a\r\na=inactive", "a\0"] {
            assert!(validate(id).is_err());
        }
    }

    #[test]
    fn rewrites_only_the_track_part_of_selected_sections() {
        let sent = rewrite_sdp(SDP, |mid, _| (mid == Some("0")).then(|| "my mic".into()));
        assert_eq!(
            sent,
            SDP.replace("stream-a browser-a", "stream-a mistid%my%20mic")
        );
        assert_eq!(from_sdp(&sent, "0").as_deref(), Some("my mic"));
        assert_eq!(from_sdp(&sent, "1").as_deref(), Some("browser-v"));
        assert_eq!(from_sdp(&sent, "2"), None);
        assert_eq!(from_sdp(&sent, "9"), None);
        assert_eq!(rewrite_sdp(SDP, |_, _| None), SDP);
    }

    #[test]
    fn encodes_raw_ids_containing_spaces() {
        let raw = SDP.replace("browser-a", "my mic").replace(
            "a=ssrc:1 cname:x\r\n",
            "a=ssrc:1 cname:x\r\na=ssrc:1 label:my mic\r\n",
        );
        let sent = rewrite_sdp(&raw, |_, id| Some(id.to_owned()));
        assert!(sent.contains("a=ssrc:1 label:mistid%my%20mic\r\n"));
        assert_eq!(sent.matches("stream-a mistid%my%20mic\r\n").count(), 2);
        assert_eq!(from_sdp(&sent, "0").as_deref(), Some("my mic"));
    }

    #[test]
    fn a_stopped_section_does_not_keep_the_id_of_a_republished_track() {
        let stopped = SDP.replace("a=sendrecv", "a=recvonly");
        let sent = rewrite_sdp(&stopped, |_, id| Some(id.to_owned()));
        assert!(!sent.contains("browser-a") && sent.contains("a=ssrc:1 cname:x\r\n"));
        assert_eq!(from_sdp(&sent, "0"), None);
        assert_eq!(from_sdp(&sent, "1").as_deref(), Some("browser-v"));
    }

    #[test]
    fn reports_which_sections_still_send() {
        assert!(is_sending(SDP, "0") && is_sending(SDP, "1"));
        assert!(!is_sending(SDP, "9"));
        assert!(!is_sending(&SDP.replace("a=sendonly", "a=inactive"), "1"));
        assert!(!is_sending(&SDP.replace("a=sendrecv", "a=recvonly"), "0"));
        let zero_port = SDP.replace("m=video 9", "m=video 0");
        assert!(!is_sending(&zero_port, "1"));
        let bundle_only = zero_port.replace("a=mid:1", "a=bundle-only\r\na=mid:1");
        assert!(is_sending(&bundle_only, "1"));
    }
}
