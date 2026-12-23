use super::OverlayRouter;
use crate::action::{OverlayAction, SendLane};
use crate::overlay::OverlayEnvelope;
use crate::signaling::MessageContent;
use crate::types::{DeliveryMethod, NodeId};
use bytes::Bytes;

#[derive(Debug, Clone)]
pub struct HandleEnvelopeResult {
    pub actions: Vec<OverlayAction>,
    pub should_deliver: bool,
}

enum ForwardTargets {
    Broadcast(Vec<NodeId>),
    Unicast(NodeId),
    None,
}

impl ForwardTargets {
    fn has_targets(&self) -> bool {
        !matches!(self, Self::None)
    }
}

impl OverlayRouter {
    pub fn handle_envelope(&self, envelope: OverlayEnvelope, from: NodeId) -> HandleEnvelopeResult {
        self.handle_received_envelope(envelope, from, None)
    }

    /// Queued transport events retain their original link generation.
    pub fn handle_received_envelope(
        &self,
        envelope: OverlayEnvelope,
        from: NodeId,
        arrival: Option<crate::overlay::nd::Arrival>,
    ) -> HandleEnvelopeResult {
        let mut actions = Vec::new();
        // A position is authoritative only on its owner's transport link.
        // Never forward ND controls, learn a route from them, reorder them as
        // application messages or hand them to a legacy strategy.
        if envelope.is_nd_control() {
            if let (Some(nd), MessageContent::Overlay(msg)) = (self.nd(), &envelope.content) {
                let arrival = arrival.unwrap_or_else(|| nd.arrival());
                if let Some(clear) = nd.note_control_activity(&from, arrival) {
                    if clear {
                        actions.push(OverlayAction::ClearSuspect { to: from.clone() });
                    }
                    if envelope.from == from
                        && envelope.to == self.local_node_id
                        && envelope.seq == 0
                        && envelope.hop_count == 0
                        && envelope.msg_id != 0
                        && self.mark_seen(&envelope)
                    {
                        nd.receive_at(&from, msg.message_type, &msg.payload, arrival);
                    }
                }
            }
            return HandleEnvelopeResult {
                actions,
                should_deliver: false,
            };
        }
        // `from` is the transport neighbor. Even a duplicate is evidence
        // that this link is alive.
        let clear = match self.nd() {
            Some(nd) => nd.pings().note_inbound_activity(&from),
            None => crate::stats::STATS.note_inbound_activity(&from),
        };
        if clear {
            actions.push(OverlayAction::ClearSuspect { to: from.clone() });
        }
        if !self.mark_seen(&envelope) {
            return HandleEnvelopeResult {
                actions,
                should_deliver: false,
            };
        }

        let is_broadcast = envelope.to.is_broadcast();
        actions.extend(self.deliver_to_strategies(&envelope, is_broadcast));

        if Self::can_forward(&envelope) {
            let targets = self.forward_targets(&envelope, &from, is_broadcast);
            actions.extend(self.forward_actions(envelope, targets));
        }

        HandleEnvelopeResult {
            actions,
            should_deliver: true,
        }
    }

    fn mark_seen(&self, envelope: &OverlayEnvelope) -> bool {
        if envelope.from == self.local_node_id {
            return false;
        }

        self.seen_envelopes
            .lock()
            .expect("seen_envelopes lock poisoned")
            .check_and_insert(&envelope.from, envelope.msg_id)
    }

    pub(crate) fn remember_outgoing(&self, envelope: &OverlayEnvelope) {
        self.seen_envelopes
            .lock()
            .expect("seen_envelopes lock poisoned")
            .check_and_insert(&envelope.from, envelope.msg_id);
    }

    pub fn learn_route(&self, source: &NodeId, from: &NodeId) {
        if !self.should_learn_route(source, from) {
            return;
        }

        let mut rt = self
            .routing_table
            .lock()
            .expect("routing_table lock poisoned");
        rt.add_route(source.clone(), from.clone());
    }

    fn can_forward(envelope: &OverlayEnvelope) -> bool {
        envelope.hop_count > 0
    }

    fn should_learn_route(&self, source: &NodeId, from: &NodeId) -> bool {
        *source != self.local_node_id && *source != *from
    }

    fn should_deliver_to_strategies(&self, envelope: &OverlayEnvelope, is_broadcast: bool) -> bool {
        is_broadcast || envelope.to == self.local_node_id
    }

    fn is_local_destination(&self, envelope: &OverlayEnvelope) -> bool {
        envelope.to == self.local_node_id
    }

    /// Resolves the next forwarding target with a single routing table lock.
    fn forward_targets(
        &self,
        envelope: &OverlayEnvelope,
        from: &NodeId,
        is_broadcast: bool,
    ) -> ForwardTargets {
        let rt = self
            .routing_table
            .lock()
            .expect("routing_table lock poisoned");

        if is_broadcast {
            return ForwardTargets::Broadcast(
                rt.connected_nodes
                    .iter()
                    .filter(|id| **id != *from && **id != self.local_node_id)
                    .cloned()
                    .collect(),
            );
        }

        if self.is_local_destination(envelope) {
            return ForwardTargets::None;
        }

        ForwardTargets::Unicast(
            rt.get_next_hop(&envelope.to)
                .unwrap_or_else(|| envelope.to.clone()),
        )
    }

    /// Passes overlay messages to strategies when the envelope is local or broadcast.
    fn deliver_to_strategies(
        &self,
        envelope: &OverlayEnvelope,
        is_broadcast: bool,
    ) -> Vec<OverlayAction> {
        if !self.should_deliver_to_strategies(envelope, is_broadcast) {
            return Vec::new();
        }

        let MessageContent::Overlay(overlay_msg) = &envelope.content else {
            return Vec::new();
        };

        self.handle_overlay_message(
            envelope.from.clone(),
            overlay_msg.message_type,
            &overlay_msg.payload,
        )
    }

    /// Decrements the hop count and creates actions for the resolved forward targets.
    fn forward_actions(
        &self,
        mut envelope: OverlayEnvelope,
        targets: ForwardTargets,
    ) -> Vec<OverlayAction> {
        if !targets.has_targets() {
            return Vec::new();
        }

        let lane = SendLane::classify(&envelope.content, envelope.to.is_broadcast());
        // Delivery method is absent from the wire. Only validated seq-0 chunks
        // can be reclassified; other relays use reliable ordered, preserving seq.
        let method = crate::transport::send::storage_delivery(
            DeliveryMethod::ReliableOrdered,
            lane,
            envelope.seq,
            self.transfer.bulk_channel,
        );
        envelope.hop_count -= 1;
        let Ok(serialized) = crate::overlay::wire::serialize(&envelope) else {
            return Vec::new();
        };
        let data = Bytes::from(serialized);

        match targets {
            ForwardTargets::Broadcast(neighbors) => neighbors
                .into_iter()
                .map(|to| OverlayAction::SendMessage {
                    to,
                    data: data.clone(),
                    method,
                    lane,
                })
                .collect(),
            ForwardTargets::Unicast(next_hop) => vec![OverlayAction::SendMessage {
                to: next_hop,
                data,
                method,
                lane,
            }],
            ForwardTargets::None => Vec::new(),
        }
    }
}
