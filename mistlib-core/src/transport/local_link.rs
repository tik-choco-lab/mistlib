//! Local link: a WebSocket between a browser node and a native node of the
//! same room on the same machine, for browsers that cannot use WebRTC. The
//! peer relay then reaches the other members through that native node.
//!
//! Handshake (JSON text messages), then binary data frames:
//!
//! ```text
//! browser → native  hello { v, room, node, nonce, maxMessage }
//! native  → browser hello { v, room, node, nonce, maxMessage }
//! native  → browser proof { mac }
//! browser → native  proof { mac }
//! ```
//!
//! The proofs show that each side holds the signaling key of the node id it
//! claims (`Signaler::peer_link_secret`), so neither another web page nor
//! another local program can join a room or pose as a member through it. The
//! data frames themselves are not encrypted; they never leave the machine.
use crate::types::{DeliveryMethod, NodeId};
use bytes::{BufMut, Bytes, BytesMut};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use web_time::Duration;

pub const VERSION: u32 = 1;
/// Upper bound for a handshake message and for the ids in it.
pub const MAX_CONTROL_BYTES: usize = 4096;
const MAX_ID_LEN: usize = 256;
/// Each side waits this long for the other's signaling key and proof.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
/// How often a missing signaling key is looked up again.
pub const KEY_POLL: Duration = Duration::from_millis(250);
/// How often members of unknown identity are asked for their key.
pub const KEY_REQUEST_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    pub v: u32,
    pub room: String,
    pub node: NodeId,
    pub nonce: String,
    /// The largest message this side accepts.
    pub max_message: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "camelCase")]
pub enum Control {
    Hello(Hello),
    Proof { mac: String },
    Error { reason: String },
}

impl Control {
    pub fn encode(&self) -> String {
        serde_json::to_string(self).expect("control messages always serialize")
    }

    pub fn decode(text: &str) -> Option<Self> {
        if text.len() > MAX_CONTROL_BYTES {
            return None;
        }
        serde_json::from_str(text).ok()
    }
}

impl Hello {
    pub fn new(room: String, node: NodeId, max_message: u32) -> Self {
        Self {
            v: VERSION,
            room,
            node,
            nonce: hex(&rand::random::<[u8; 32]>()),
            max_message,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.v == VERSION
            && !self.room.is_empty()
            && !self.node.0.is_empty()
            && !self.node.is_broadcast()
            && self.node.0.len() <= MAX_ID_LEN
            && self.nonce.len() == 64
            && self.max_message > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Browser,
    Native,
}

/// Both hellos of one handshake; what the proofs are computed over.
#[derive(Debug, Clone)]
pub struct Transcript {
    pub browser: Hello,
    pub native: Hello,
}

impl Transcript {
    pub fn proof(&self, secret: &[u8; 32], prover: Role) -> String {
        let label: &[u8] = match prover {
            Role::Browser => b"browser",
            Role::Native => b"native",
        };
        let mut info = Vec::new();
        for part in [
            label,
            self.browser.room.as_bytes(),
            self.browser.node.0.as_bytes(),
            self.native.node.0.as_bytes(),
            self.browser.nonce.as_bytes(),
            self.native.nonce.as_bytes(),
        ] {
            info.extend_from_slice(&(part.len() as u32).to_le_bytes());
            info.extend_from_slice(part);
        }
        let mut mac = [0u8; 32];
        Hkdf::<Sha256>::new(Some(b"mist-local-link:proof:v1"), secret)
            .expand(&info, &mut mac)
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        hex(&mac)
    }

    pub fn verify(&self, secret: &[u8; 32], prover: Role, mac: &str) -> bool {
        let expected = self.proof(secret, prover);
        // No early exit: the comparison time must not reveal a prefix.
        expected.len() == mac.len()
            && expected
                .bytes()
                .zip(mac.bytes())
                .fold(0, |diff, (a, b)| diff | (a ^ b))
                == 0
    }

    pub fn message_limit(&self) -> u32 {
        self.browser.max_message.min(self.native.max_message)
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// One binary message: the delivery method, then the link payload.
pub fn encode_frame(method: DeliveryMethod, data: &[u8]) -> Bytes {
    let mut frame = BytesMut::with_capacity(data.len() + 1);
    frame.put_u8(method as u32 as u8);
    frame.put_slice(data);
    frame.freeze()
}

/// `None` for an empty message or an unknown method.
pub fn decode_frame(mut frame: Bytes) -> Option<Bytes> {
    let method = *frame.first()?;
    if method > DeliveryMethod::ReliableUnordered as u32 as u8 {
        return None;
    }
    Some(frame.split_off(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transcript() -> Transcript {
        let hello = |node: &str| Hello::new("room".into(), NodeId(node.into()), 1000);
        Transcript {
            browser: hello("b"),
            native: hello("n"),
        }
    }

    #[test]
    fn proofs_bind_secret_role_room_ids_and_nonces() {
        let t = transcript();
        let mac = t.proof(&[1; 32], Role::Native);
        assert!(t.verify(&[1; 32], Role::Native, &mac));
        assert!(!t.verify(&[2; 32], Role::Native, &mac));
        assert!(!t.verify(&[1; 32], Role::Browser, &mac));
        assert!(!t.verify(&[1; 32], Role::Native, ""));
        type Edit = fn(&mut Transcript);
        let edits: [Edit; 5] = [
            |t| t.browser.room = "other".into(),
            |t| t.browser.node = NodeId("x".into()),
            |t| t.native.node = NodeId("x".into()),
            |t| t.browser.nonce = "0".repeat(64),
            |t| t.native.nonce = "0".repeat(64),
        ];
        for edit in edits {
            let mut other = t.clone();
            edit(&mut other);
            assert!(!other.verify(&[1; 32], Role::Native, &mac));
        }
    }

    #[test]
    fn control_and_data_frames_round_trip() {
        let t = transcript();
        for message in [
            Control::Hello(t.browser.clone()),
            Control::Proof { mac: "ab".into() },
            Control::Error {
                reason: "no".into(),
            },
        ] {
            assert_eq!(Control::decode(&message.encode()), Some(message));
        }
        assert_eq!(Control::decode(&"x".repeat(MAX_CONTROL_BYTES + 1)), None);
        assert!(t.browser.is_valid());
        let invalid = Hello {
            v: 2,
            ..t.browser.clone()
        };
        assert!(!invalid.is_valid());
        let frame = encode_frame(DeliveryMethod::Unreliable, b"data");
        assert_eq!(decode_frame(frame), Some(Bytes::from_static(b"data")));
        assert_eq!(decode_frame(Bytes::new()), None);
        assert_eq!(decode_frame(Bytes::from_static(&[9, 1])), None);
    }
}
