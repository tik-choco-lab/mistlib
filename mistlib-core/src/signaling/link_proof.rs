//! Attaches node key proofs to outgoing Offers and Answers and checks them on
//! incoming ones (see [`crate::node_identity`]). Every link of a room, WebRTC
//! or ICE+QUIC, over any signaling route, passes through here.

use super::{SignalingData, SignalingType};
use crate::error::{MistError, Result};
use crate::node_identity::{link_statement, NodeIdentity, NodeProof};
use crate::types::NodeId;
use std::sync::Arc;

/// Session-level SDP attribute. Parsers ignore attributes they do not know.
const SDP_PREFIX: &str = "a=mist-node-proof:";
const SDP_SUFFIX: &str = "\r\n";
/// First member of a JSON payload. Readers ignore members they do not know.
const JSON_PREFIX: &str = "{\"nodeProof\":\"";
const JSON_SUFFIX: &str = "\",";

/// One room's guard. The default one has no identity to prove, and refuses
/// every key-bound sender because it cannot tell whether it is the receiver.
#[derive(Clone, Default)]
pub(super) struct LinkGuard {
    pub(super) room: String,
    pub(super) local: Option<NodeId>,
    pub(super) identity: Option<Arc<NodeIdentity>>,
}

fn establishes_link(kind: &SignalingType) -> bool {
    matches!(
        kind,
        SignalingType::Offer
            | SignalingType::Answer
            | SignalingType::IceQuicOffer
            | SignalingType::IceQuicAnswer
    )
}

/// Adds the proof without changing any other byte, so that [`detach`] gives
/// back exactly what was signed. Payloads are a JSON object or a bare SDP.
fn attach(payload: &str, proof: &str) -> String {
    match payload.strip_prefix('{') {
        Some(rest) => format!("{JSON_PREFIX}{proof}{JSON_SUFFIX}{rest}"),
        None => format!("{payload}{SDP_PREFIX}{proof}{SDP_SUFFIX}"),
    }
}

fn detach(payload: &str) -> Option<(String, NodeProof)> {
    if let Some(rest) = payload.strip_prefix(JSON_PREFIX) {
        let proof = NodeProof::decode(rest.get(..NodeProof::ENCODED_LEN)?)?;
        let rest = rest[NodeProof::ENCODED_LEN..].strip_prefix(JSON_SUFFIX)?;
        return Some((format!("{{{rest}"), proof));
    }
    let rest = payload.strip_suffix(SDP_SUFFIX)?;
    let start = rest.len().checked_sub(NodeProof::ENCODED_LEN)?;
    let proof = NodeProof::decode(rest.get(start..)?)?;
    let payload = rest[..start].strip_suffix(SDP_PREFIX)?;
    Some((payload.to_string(), proof))
}

impl LinkGuard {
    /// Proves that this node wrote an outgoing Offer or Answer.
    pub(super) async fn seal(&self, data: &mut SignalingData) -> Result<()> {
        let Some(identity) = &self.identity else {
            return Ok(());
        };
        if !establishes_link(&data.signaling_type) {
            return Ok(());
        }
        let statement = link_statement(
            &self.room,
            &data.sender_id,
            &data.receiver_id,
            &data.signaling_type,
            &data.data,
        );
        let proof = identity.prove(&statement).await?;
        if !proof.proves(&data.sender_id, &statement) {
            return Err(MistError::Signaling(format!(
                "cannot prove an offer or answer in the name of {}",
                data.sender_id
            )));
        }
        data.data = attach(&data.data, &proof.encode());
        Ok(())
    }

    /// Checks an incoming message and takes the proof off. `false` means that a
    /// key-bound sender did not write it for this node in this room.
    pub(super) fn open(&self, data: &mut SignalingData) -> bool {
        if !establishes_link(&data.signaling_type) || !data.sender_id.is_key_bound() {
            return true;
        }
        let Some(local) = &self.local else {
            return false;
        };
        let Some((payload, proof)) = detach(&data.data) else {
            return false;
        };
        let statement = link_statement(
            &self.room,
            &data.sender_id,
            local,
            &data.signaling_type,
            &payload,
        );
        if !proof.proves(&data.sender_id, &statement) {
            return false;
        }
        data.data = payload;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_identity::tests::test_identity;

    const SDP: &str = "v=0\r\na=fingerprint:sha-256 AB\r\nm=application 9 X\r\n";
    const JSON: &str = r#"{"reliableUnordered":1,"i":7,"s":"v=0\r\n"}"#;

    fn guard(room: &str, local: &NodeId, identity: Option<Arc<NodeIdentity>>) -> LinkGuard {
        LinkGuard {
            room: room.into(),
            local: Some(local.clone()),
            identity,
        }
    }

    fn message(from: &NodeId, to: &NodeId, kind: SignalingType, data: &str) -> SignalingData {
        SignalingData {
            sender_id: from.clone(),
            receiver_id: to.clone(),
            room_id: "room".into(),
            data: data.into(),
            signaling_type: kind,
        }
    }

    #[tokio::test]
    async fn sealed_messages_open_to_the_original_payload() {
        let alice = test_identity(1);
        let (a, b) = (alice.node_id(), NodeId("bob".into()));
        let sender = guard("room", &a, Some(alice));
        let receiver = guard("room", &b, None);
        for kind in [
            SignalingType::Offer,
            SignalingType::Answer,
            SignalingType::IceQuicOffer,
            SignalingType::IceQuicAnswer,
        ] {
            for payload in [SDP, JSON] {
                let mut data = message(&a, &b, kind.clone(), payload);
                sender.seal(&mut data).await.unwrap();
                assert_ne!(data.data, payload);
                assert!(receiver.open(&mut data));
                assert_eq!(data.data, payload);
            }
        }
    }

    #[tokio::test]
    async fn builds_that_predate_the_proof_still_read_the_payload() {
        let alice = test_identity(1);
        let (a, b) = (alice.node_id(), NodeId("bob".into()));
        let sender = guard("room", &a, Some(alice));
        let mut data = message(&a, &b, SignalingType::Offer, JSON);
        sender.seal(&mut data).await.unwrap();
        let old: super::super::NegotiationEnvelope = serde_json::from_str(&data.data).unwrap();
        assert_eq!((old.id, old.sdp.as_str()), (7, "v=0\r\n"));
        let mut data = message(&a, &b, SignalingType::Offer, SDP);
        sender.seal(&mut data).await.unwrap();
        assert!(data.data.starts_with(SDP));
    }

    #[tokio::test]
    async fn anything_but_the_key_holders_own_message_is_refused() {
        let (alice, mallory) = (test_identity(1), test_identity(2));
        let (a, b, m) = (alice.node_id(), NodeId("bob".into()), mallory.node_id());
        let receiver = guard("room", &b, None);
        let mut sealed = message(&a, &b, SignalingType::Offer, JSON);
        guard("room", &a, Some(alice))
            .seal(&mut sealed)
            .await
            .unwrap();
        let refused = |guard: &LinkGuard, data: &SignalingData| {
            let mut data = data.clone();
            !guard.open(&mut data)
        };
        assert!(!refused(&receiver, &sealed));

        let no_proof = message(&a, &b, SignalingType::Offer, JSON);
        assert!(refused(&receiver, &no_proof));
        let mut changed = sealed.clone();
        changed.data = changed.data.replace("v=0", "v=1");
        assert!(refused(&receiver, &changed));
        let mut as_answer = sealed.clone();
        as_answer.signaling_type = SignalingType::Answer;
        assert!(refused(&receiver, &as_answer));
        // Passed on to another node, or into another room.
        assert!(refused(&guard("room", &m, None), &sealed));
        assert!(refused(&guard("other", &b, None), &sealed));
        // Mallory's valid proof does not cover Alice's ID.
        let mut own = message(&m, &b, SignalingType::Offer, JSON);
        guard("room", &m, Some(mallory.clone()))
            .seal(&mut own)
            .await
            .unwrap();
        assert!(!refused(&receiver, &own));
        own.sender_id = a.clone();
        assert!(refused(&receiver, &own));
        // Mallory's node cannot be made to seal in Alice's name either.
        let mut in_her_name = message(&a, &b, SignalingType::Offer, JSON);
        assert!(guard("room", &m, Some(mallory))
            .seal(&mut in_her_name)
            .await
            .is_err());
        // A guard that was never configured trusts nobody.
        assert!(refused(&LinkGuard::default(), &sealed));
    }

    #[tokio::test]
    async fn peers_without_a_key_are_untouched() {
        let (a, b) = (NodeId("alice".into()), NodeId("bob".into()));
        let mut data = message(&a, &b, SignalingType::Offer, SDP);
        guard("room", &a, None).seal(&mut data).await.unwrap();
        assert_eq!(data.data, SDP);
        assert!(LinkGuard::default().open(&mut data));
        assert_eq!(data.data, SDP);
        // Messages that carry no certificate need no proof.
        let bound = test_identity(1).node_id();
        let mut candidate = message(&bound, &b, SignalingType::Candidate, "c");
        assert!(LinkGuard::default().open(&mut candidate));
    }
}
