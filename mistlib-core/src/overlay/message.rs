use crate::signaling::MessageContent;
use crate::types::NodeId;
use rand::Rng;
use serde::{Deserialize, Serialize};

pub const OVERLAY_MSG_HEARTBEAT: u32 = 0;
pub const OVERLAY_MSG_REQUEST_NODE_LIST: u32 = 1;
pub const OVERLAY_MSG_NODE_LIST: u32 = 2;
pub const OVERLAY_MSG_PING: u32 = 3;
pub const OVERLAY_MSG_PONG: u32 = 4;
/// 旧 NodeList mode の位置更新メッセージ。現在の送信側は self を含む NodeList を使う。
pub const OVERLAY_MSG_POSITION: u32 = 5;
/// ND v1 is hop-local. These types never carry application data.
pub const OVERLAY_MSG_ND_POSITION: u32 = u32::from_le_bytes(*b"NDP1");
pub const OVERLAY_MSG_ND_LIST: u32 = u32::from_le_bytes(*b"NDL1");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayMessage {
    pub message_type: u32,
    pub payload: Vec<u8>,
}

impl OverlayMessage {
    pub fn is_nd_control(&self) -> bool {
        matches!(
            self.message_type,
            OVERLAY_MSG_ND_POSITION | OVERLAY_MSG_ND_LIST
        )
    }

    pub fn is_internal_control(&self) -> bool {
        self.is_nd_control()
            || matches!(
                self.message_type,
                OVERLAY_MSG_HEARTBEAT
                    | OVERLAY_MSG_REQUEST_NODE_LIST
                    | OVERLAY_MSG_NODE_LIST
                    | OVERLAY_MSG_PING
                    | OVERLAY_MSG_PONG
                    | OVERLAY_MSG_POSITION
            )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayEnvelope {
    pub from: NodeId,
    pub to: NodeId,
    pub msg_id: u64,
    /// Per-destination end-to-end sequence number for `ReliableOrdered` unicast.
    /// `0` means "no sequencing" (broadcasts, control messages, legacy) and
    /// bypasses the receiver's reorder buffer.
    pub seq: u64,
    pub hop_count: u32,
    pub content: MessageContent,
}

/// Content on its way to the application, with the neighbour that handed it over.
#[derive(Debug, Clone)]
pub struct ReceivedMessage {
    /// The transport neighbour the frame arrived from. Kept per message: a
    /// source's frames can arrive over different neighbours and be released
    /// from the reorder buffer together.
    pub via: NodeId,
    pub content: MessageContent,
}

impl OverlayEnvelope {
    pub fn is_nd_control(&self) -> bool {
        matches!(&self.content, MessageContent::Overlay(msg) if msg.is_nd_control())
    }

    /// Whether the content may be accepted from the transport neighbour `hop`.
    ///
    /// `from` and `SignalingData::sender_id` are written by the sender and are
    /// not authenticated end to end. Topology control and signaling are only
    /// ever meant for a direct neighbour, so they must name the authenticated
    /// link they arrived on. Application content may be relayed and is not
    /// covered: its `from` stays a claim.
    pub fn origin_matches_hop(&self, hop: &NodeId) -> bool {
        match &self.content {
            MessageContent::Data(data) => {
                !data.signaling_type.is_local_only() && self.from == *hop && data.sender_id == *hop
            }
            MessageContent::Overlay(msg) if msg.is_internal_control() => self.from == *hop,
            MessageContent::Overlay(_) | MessageContent::Raw(_) => true,
        }
    }

    pub fn new(from: NodeId, to: NodeId, hop_count: u32, content: MessageContent) -> Self {
        Self {
            from,
            to,
            msg_id: Self::random_msg_id(),
            seq: 0,
            hop_count,
            content,
        }
    }

    pub fn without_msg_id(
        from: NodeId,
        to: NodeId,
        hop_count: u32,
        content: MessageContent,
    ) -> Self {
        Self {
            from,
            to,
            msg_id: 0,
            seq: 0,
            hop_count,
            content,
        }
    }

    /// Sets the end-to-end sequence number, consuming and returning the envelope.
    pub fn with_seq(mut self, seq: u64) -> Self {
        self.seq = seq;
        self
    }

    fn random_msg_id() -> u64 {
        loop {
            let id = rand::thread_rng().gen::<u64>();
            if id != 0 {
                return id;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dnve3_control_messages_are_internal() {
        for message_type in [
            OVERLAY_MSG_HEARTBEAT,
            OVERLAY_MSG_REQUEST_NODE_LIST,
            OVERLAY_MSG_NODE_LIST,
            OVERLAY_MSG_PING,
            OVERLAY_MSG_PONG,
            OVERLAY_MSG_POSITION,
            OVERLAY_MSG_ND_POSITION,
            OVERLAY_MSG_ND_LIST,
        ] {
            assert!(OverlayMessage {
                message_type,
                payload: Vec::new(),
            }
            .is_internal_control());
        }
    }

    #[test]
    fn application_overlay_messages_are_not_internal() {
        assert!(!OverlayMessage {
            message_type: 100,
            payload: Vec::new(),
        }
        .is_internal_control());
    }
}
