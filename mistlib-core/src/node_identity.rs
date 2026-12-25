//! Node IDs that are bound to a host-provided Ed25519 key.
//!
//! A NodeId is normally whatever the host chose, and nothing stops another
//! room member from announcing the same one. A host that owns a key can use
//! [`node_id_for_public_key`] instead. Such an ID commits to its key, so any
//! peer can check a claim to it without a registry, and MistLib refuses every
//! claim that does not come with a signature by that key:
//!
//! - [`signaling_key_statement`]: this (temporary) Nostr key speaks for the
//!   node. Without it a message in the node's name is dropped, so no
//!   `joined_at` can move the node to someone else's signaling key.
//! - [`link_statement`]: this Offer or Answer, with the certificate
//!   fingerprint in it, was written by the node, in this room, for this peer.
//!   The DTLS / QUIC handshake then proves possession of that certificate.
//!
//! MistLib never sees the secret key and knows nothing about what the key
//! means to the application (a DID, an account, ...).

use crate::error::{MistError, Result};
use crate::signaling::SignalingType;
use crate::types::{HostSendSync, NodeId};
use async_trait::async_trait;
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::sync::Arc;

pub const PUBLIC_KEY_LEN: usize = 32;
pub const SIGNATURE_LEN: usize = 64;

const NODE_ID_DOMAIN: &[u8] = b"mistlib/node-id/v1\0";
const SIGNALING_KEY_DOMAIN: &[u8] = b"mistlib/signaling-key/v1\0";
const LINK_DOMAIN: &[u8] = b"mistlib/link/v1\0";

const KEY_BOUND_PREFIX: &str = "k1";
/// 128 bits of the digest, in hex.
const KEY_BOUND_HEX_LEN: usize = 32;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn is_lower_hex(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The NodeId that commits to `public_key`: `k1` followed by the first 128 bits
/// of `SHA-256("mistlib/node-id/v1\0" || public_key)` in lowercase hex.
pub fn node_id_for_public_key(public_key: &[u8; PUBLIC_KEY_LEN]) -> NodeId {
    let digest = Sha256::new()
        .chain_update(NODE_ID_DOMAIN)
        .chain_update(public_key)
        .finalize();
    NodeId(format!(
        "{KEY_BOUND_PREFIX}{}",
        hex(&digest[..KEY_BOUND_HEX_LEN / 2])
    ))
}

impl NodeId {
    /// Whether this ID has the form [`node_id_for_public_key`] produces. Only
    /// the holder of its key can use it: signaling without a proof is refused.
    pub fn is_key_bound(&self) -> bool {
        self.0
            .strip_prefix(KEY_BOUND_PREFIX)
            .is_some_and(|hex| hex.len() == KEY_BOUND_HEX_LEN && is_lower_hex(hex))
    }
}

/// Length-prefixed fields, so that no two field lists encode alike.
fn statement(domain: &[u8], fields: &[&[u8]]) -> Vec<u8> {
    let mut out = domain.to_vec();
    for field in fields {
        out.extend_from_slice(&(field.len() as u32).to_be_bytes());
        out.extend_from_slice(field);
    }
    out
}

/// "`signaling_pubkey` speaks for `node`."
pub fn signaling_key_statement(node: &NodeId, signaling_pubkey: &str) -> Vec<u8> {
    statement(
        SIGNALING_KEY_DOMAIN,
        &[node.0.as_bytes(), signaling_pubkey.as_bytes()],
    )
}

/// "`from` sends `payload` (an Offer or Answer, which carries the certificate
/// fingerprint) to `to` in `room`." The payload enters as its SHA-256.
pub fn link_statement(
    room: &str,
    from: &NodeId,
    to: &NodeId,
    kind: &SignalingType,
    payload: &str,
) -> Vec<u8> {
    statement(
        LINK_DOMAIN,
        &[
            room.as_bytes(),
            from.0.as_bytes(),
            to.0.as_bytes(),
            format!("{kind:?}").as_bytes(),
            &Sha256::digest(payload.as_bytes()),
        ],
    )
}

/// A public key and its signature over one statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeProof {
    public_key: [u8; PUBLIC_KEY_LEN],
    signature: [u8; SIGNATURE_LEN],
}

impl NodeProof {
    /// Length of [`Self::encode`]'s output.
    pub const ENCODED_LEN: usize = (PUBLIC_KEY_LEN + SIGNATURE_LEN) * 2;

    /// Whether the key `node` commits to signed `statement`.
    pub fn proves(&self, node: &NodeId, statement: &[u8]) -> bool {
        node_id_for_public_key(&self.public_key) == *node
            && VerifyingKey::from_bytes(&self.public_key).is_ok_and(|key| {
                // Strict: rejects small-order keys, which verify anything.
                key.verify_strict(statement, &Signature::from_bytes(&self.signature))
                    .is_ok()
            })
    }

    /// Lowercase hex of the public key, then of the signature.
    pub fn encode(&self) -> String {
        hex(&self.public_key) + &hex(&self.signature)
    }

    pub fn decode(text: &str) -> Option<Self> {
        if text.len() != Self::ENCODED_LEN || !is_lower_hex(text) {
            return None;
        }
        let bytes = (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
            .collect::<Option<Vec<u8>>>()?;
        let (public_key, signature) = bytes.split_at(PUBLIC_KEY_LEN);
        Some(Self {
            public_key: public_key.try_into().ok()?,
            signature: signature.try_into().ok()?,
        })
    }
}

/// Signs with the host's key. The message is one of this module's statements
/// and must be signed as is (plain Ed25519).
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
pub trait NodeSigner: HostSendSync {
    async fn sign(&self, message: &[u8]) -> Result<[u8; SIGNATURE_LEN]>;
}

/// This node's key: the public half, and a way to have the host sign.
#[derive(Clone)]
pub struct NodeIdentity {
    public_key: [u8; PUBLIC_KEY_LEN],
    signer: Arc<dyn NodeSigner>,
}

impl NodeIdentity {
    pub fn new(public_key: &[u8], signer: Arc<dyn NodeSigner>) -> Result<Self> {
        let public_key: [u8; PUBLIC_KEY_LEN] = public_key.try_into().map_err(|_| {
            MistError::Config("the node public key must be 32 bytes (Ed25519)".into())
        })?;
        if !VerifyingKey::from_bytes(&public_key).is_ok_and(|key| !key.is_weak()) {
            return Err(MistError::Config(
                "the node public key is not a usable Ed25519 key".into(),
            ));
        }
        Ok(Self { public_key, signer })
    }

    pub fn node_id(&self) -> NodeId {
        node_id_for_public_key(&self.public_key)
    }

    /// Has the host sign `statement` and checks the result, so that a wrong key
    /// or signer fails here and not silently at every peer.
    pub async fn prove(&self, statement: &[u8]) -> Result<NodeProof> {
        let proof = NodeProof {
            public_key: self.public_key,
            signature: self.signer.sign(statement).await?,
        };
        if !proof.proves(&self.node_id(), statement) {
            return Err(MistError::Signaling(
                "the node signer returned a signature that does not match its public key".into(),
            ));
        }
        Ok(proof)
    }
}

/// Checks before joining that `local` and the configured key belong together.
/// Peers would refuse a key-bound ID that cannot prove itself, and a key that
/// does not match the ID would never be used.
pub fn check_local_identity(local: &NodeId, identity: Option<&NodeIdentity>) -> Result<()> {
    match identity {
        Some(identity) if identity.node_id() != *local => Err(MistError::Config(format!(
            "the node key belongs to node ID {}, but this node was initialized as {local}",
            identity.node_id()
        ))),
        None if local.is_key_bound() => Err(MistError::Config(format!(
            "node ID {local} is bound to a key; set the node identity before joining"
        ))),
        _ => Ok(()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    /// A signer with a fixed dummy key.
    pub(crate) struct TestSigner(pub SigningKey);

    #[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
    #[cfg_attr(not(target_arch = "wasm32"), async_trait)]
    impl NodeSigner for TestSigner {
        async fn sign(&self, message: &[u8]) -> Result<[u8; SIGNATURE_LEN]> {
            Ok(self.0.sign(message).to_bytes())
        }
    }

    pub(crate) fn test_identity(seed: u8) -> Arc<NodeIdentity> {
        let key = SigningKey::from_bytes(&[seed; 32]);
        let public_key = key.verifying_key().to_bytes();
        Arc::new(NodeIdentity::new(&public_key, Arc::new(TestSigner(key))).unwrap())
    }

    #[test]
    fn node_id_is_a_fixed_function_of_the_public_key() {
        // A dummy input, not a real key: the bytes 0x00 to 0x1f.
        let node = node_id_for_public_key(&std::array::from_fn(|i| i as u8));
        // Hosts derive the same ID on their own; this vector must not change.
        assert_eq!(node.0, "k190341b12c3cd96df257152606395ce69");
        assert!(node.is_key_bound());
    }

    #[test]
    fn only_the_exact_form_is_key_bound() {
        let node = test_identity(1).node_id().0;
        for other in [
            "",
            "k1",
            "local",
            &node[2..],
            &node[..33],
            &format!("{node}0"),
            &node.to_uppercase(),
            &format!("k2{}", &node[2..]),
        ] {
            assert!(!NodeId(other.to_string()).is_key_bound(), "{other:?}");
        }
    }

    #[tokio::test]
    async fn a_proof_covers_exactly_one_statement_of_one_node() {
        let (alice, mallory) = (test_identity(1), test_identity(2));
        let (a, b, m) = (alice.node_id(), NodeId("bob".into()), mallory.node_id());
        let offer = |room, from, to, kind, sdp| link_statement(room, from, to, &kind, sdp);
        let signed = offer("room", &a, &b, SignalingType::Offer, "sdp");
        let proof = alice.prove(&signed).await.unwrap();
        assert!(proof.proves(&a, &signed));
        assert_eq!(NodeProof::decode(&proof.encode()), Some(proof.clone()));

        for other in [
            offer("other", &a, &b, SignalingType::Offer, "sdp"),
            offer("room", &m, &b, SignalingType::Offer, "sdp"),
            offer("room", &a, &m, SignalingType::Offer, "sdp"),
            offer("room", &a, &b, SignalingType::Answer, "sdp"),
            offer("room", &a, &b, SignalingType::Offer, "sdp2"),
            signaling_key_statement(&a, "sdp"),
        ] {
            assert!(!proof.proves(&a, &other));
        }
        // Mallory's own valid signature does not speak for Alice.
        let forged = mallory.prove(&signed).await.unwrap();
        assert!(!forged.proves(&a, &signed));
        // Neither does Alice's key with Mallory's signature.
        let mixed = NodeProof {
            public_key: proof.public_key,
            signature: forged.signature,
        };
        assert!(!mixed.proves(&a, &signed));
    }

    #[test]
    fn field_boundaries_are_part_of_the_statement() {
        let id = |s: &str| NodeId(s.into());
        assert_ne!(
            signaling_key_statement(&id("ab"), "c"),
            signaling_key_statement(&id("a"), "bc")
        );
    }

    #[test]
    fn malformed_proofs_do_not_decode() {
        let valid = "0".repeat(NodeProof::ENCODED_LEN);
        assert!(NodeProof::decode(&valid).is_some());
        for text in [
            String::new(),
            valid[1..].to_string(),
            format!("{valid}0"),
            valid.replacen('0', "G", 1),
            valid.replacen('0', "A", 1),
            // The right byte length, with a character across a pair boundary.
            format!("0é{}", &valid[3..]),
        ] {
            assert!(NodeProof::decode(&text).is_none());
        }
    }

    #[tokio::test]
    async fn unusable_keys_and_wrong_signers_are_reported() {
        let signer = || Arc::new(TestSigner(SigningKey::from_bytes(&[1; 32])));
        assert!(NodeIdentity::new(&[1; 31], signer()).is_err());
        // The identity point: small order, accepts forged signatures.
        let mut weak = [0; 32];
        weak[0] = 1;
        assert!(NodeIdentity::new(&weak, signer()).is_err());

        let other_key = SigningKey::from_bytes(&[2; 32]).verifying_key().to_bytes();
        let mismatched = NodeIdentity::new(&other_key, signer()).unwrap();
        assert!(mismatched.prove(b"statement").await.is_err());
    }

    #[test]
    fn local_id_and_key_must_belong_together() {
        let identity = test_identity(1);
        let bound = identity.node_id();
        let plain = NodeId("local".into());
        assert!(check_local_identity(&plain, None).is_ok());
        assert!(check_local_identity(&bound, Some(&identity)).is_ok());
        assert!(check_local_identity(&plain, Some(&identity)).is_err());
        assert!(check_local_identity(&bound, None).is_err());
        assert!(check_local_identity(&bound, Some(&test_identity(2))).is_err());
    }
}
