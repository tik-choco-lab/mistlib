//! Hop-local ND v1. Never deserialize a peer-supplied vector length. The room
//! fixes the number of f32s per record and the maximum page size in advance.
use crate::action::{OverlayAction, SendLane};
use crate::config::NdRoomConfig;
use crate::overlay::message::{OVERLAY_MSG_ND_LIST as LIST, OVERLAY_MSG_ND_POSITION as POSITION};
use crate::overlay::{wire, OverlayEnvelope, OverlayMessage};
use crate::signaling::MessageContent;
use crate::types::{DeliveryMethod, NodeId};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub(super) const MAX_ID: usize = 64;
pub(super) const LIST_ROWS: usize = 4;
const MAX_FRAME: usize = 65_536;
// Envelope v4: two length-prefixed IDs, full msg_id, seq=0, hop=0, variant,
// u32 message type and at most three bytes for the varint payload length.
const ENVELOPE: usize = 2 * (1 + MAX_ID) + 9 + 1 + 1 + 1 + 5 + 3;
const HEADER: usize = 2 + 6 + 1; // dimensions, room profile, count
const ROW: usize = 1 + 8 + 8; // ID length, session, revision (plus ID and coordinates)

/// Dimension limit for a single ND v1 record with maximum-size IDs. The cap
/// on frame size applies even when the application permits larger messages.
pub fn max_dimensions(max_message_bytes: u32) -> u32 {
    let limit = (max_message_bytes as usize).min(MAX_FRAME);
    (limit.saturating_sub(ENVELOPE + HEADER + ROW + MAX_ID) / 4) as u32
}

pub(super) fn valid_id(id: &NodeId) -> bool {
    !id.is_server()
        && !id.is_broadcast()
        && id.0 != crate::transport::peer_relay::PEER_RELAY_NODE_ID
        && id.0.len() <= MAX_ID
        && !id.0.chars().any(char::is_control)
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Point {
    pub id: NodeId,
    // NDP1 carries the owner's epoch. In NDL1 the same slot identifies a
    // discovery key to query, never an authenticated sender session.
    pub session: u64,
    pub revision: u64,
    pub coordinates: Arc<[f32]>,
}

pub(super) struct Codec {
    pub dimensions: usize,
    profile: [u8; 6],
    body: usize,
}

impl Codec {
    // Caller has validated the budget, identity, geometry and limits.
    pub fn new(room_id: &str, room: &NdRoomConfig, max_message_bytes: u32) -> Self {
        let limit = (max_message_bytes as usize).min(MAX_FRAME);
        // A configuration check, not an authenticator. Identity and room
        // membership are established by the signed Nostr discovery exchange.
        let mut hash = Sha256::new();
        hash.update(b"mistlib-nd1\0");
        hash.update(room.dimensions.to_le_bytes());
        hash.update(room.aoi_range.to_le_bytes());
        hash.update((limit as u32).to_le_bytes());
        hash.update([room.unit.len() as u8]);
        hash.update(room.unit.as_bytes());
        hash.update(room_id.as_bytes());
        let mut profile = [0; 6];
        profile.copy_from_slice(&hash.finalize()[..6]);
        Self {
            dimensions: room.dimensions as usize,
            profile,
            body: limit - ENVELOPE,
        }
    }

    pub fn features(&self) -> [String; 2] {
        let [a, b, c, d, e, f] = self.profile;
        [
            format!("nd1.{}", self.dimensions),
            format!("ndp.{a:02x}{b:02x}{c:02x}{d:02x}{e:02x}{f:02x}"),
        ]
    }

    pub fn list_limit(&self) -> usize {
        (4096 / (4 * self.dimensions + ROW + MAX_ID)).clamp(1, LIST_ROWS)
    }

    /// The transport can impose a smaller negotiated limit after discovery.
    /// Re-page lists without changing the profile agreed at join.
    pub fn for_link(&self, limit: Option<u32>) -> Self {
        let body = limit.map_or(self.body, |n| {
            self.body.min((n as usize).saturating_sub(ENVELOPE))
        });
        Self {
            dimensions: self.dimensions,
            profile: self.profile,
            body,
        }
    }

    pub fn valid(&self, coordinates: &[f32]) -> bool {
        coordinates.len() == self.dimensions
            && coordinates
                .iter()
                .all(|x| x.is_finite() && x.abs() <= 1.0e12)
    }

    /// Each page is usable independently. A list is deliberately short and
    /// the caller supplies at most LIST_ROWS candidates in priority order.
    pub fn send(
        &self,
        from: &NodeId,
        to: &NodeId,
        kind: u32,
        rows: &[&Point],
    ) -> Vec<OverlayAction> {
        if !valid_id(from)
            || !valid_id(to)
            || rows.is_empty()
            || rows.len() > LIST_ROWS
            || !matches!(kind, POSITION | LIST)
            || (kind == POSITION && rows.len() != 1)
            || rows.iter().any(|point| {
                !valid_id(&point.id)
                    || (kind == POSITION) != (&point.id == from)
                    || point.session == 0
                    || point.revision == 0
                    || !self.valid(&point.coordinates)
            })
        {
            return vec![];
        }
        let mut out = Vec::new();
        let mut remaining = rows;
        while !remaining.is_empty() {
            let mut payload = Vec::with_capacity(
                self.body
                    .min(HEADER + remaining.len() * (ROW + MAX_ID + self.dimensions * 4)),
            );
            payload.extend((self.dimensions as u16).to_le_bytes());
            payload.extend(self.profile);
            payload.push(0);
            for point in remaining {
                if payload.len() + ROW + point.id.0.len() + self.dimensions * 4 > self.body {
                    break;
                }
                payload.push(point.id.0.len() as u8);
                payload.extend(point.id.0.as_bytes());
                payload.extend(point.session.to_le_bytes());
                payload.extend(point.revision.to_le_bytes());
                for x in point.coordinates.iter() {
                    payload.extend(x.to_le_bytes());
                }
                payload[HEADER - 1] += 1;
            }
            let count = payload[HEADER - 1] as usize;
            if count == 0 {
                break;
            }
            remaining = &remaining[count..];
            let frame = OverlayEnvelope::new(
                from.clone(),
                to.clone(),
                0,
                MessageContent::Overlay(OverlayMessage {
                    message_type: kind,
                    payload,
                }),
            );
            let Ok(data) = wire::serialize(&frame) else {
                break;
            };
            if data.len() > self.body + ENVELOPE {
                break;
            }
            out.push(OverlayAction::SendMessage {
                to: to.clone(),
                data: data.into(),
                // A large point may exceed an ICE+QUIC datagram. Use the
                // bounded reliable writer, with no application stream seq.
                method: DeliveryMethod::ReliableOrdered,
                lane: SendLane::Control,
            });
        }
        out
    }

    pub fn decode(&self, from: &NodeId, kind: u32, mut buf: &[u8]) -> Option<Vec<Point>> {
        if !matches!(kind, POSITION | LIST) || !valid_id(from) || buf.len() > self.body {
            return None;
        }
        let dimensions = u16::from_le_bytes(buf.split_off(..2)?.try_into().ok()?) as usize;
        if dimensions != self.dimensions || buf.split_off(..6)? != self.profile {
            return None;
        }
        let count = *buf.split_off_first()? as usize;
        if !(1..=LIST_ROWS).contains(&count)
            || (kind == POSITION && count != 1)
            || buf.len() < count * (ROW + 1 + dimensions * 4)
        {
            return None;
        }
        let mut rows: Vec<Point> = Vec::with_capacity(count);
        for _ in 0..count {
            let len = *buf.split_off_first()? as usize;
            let id = NodeId(std::str::from_utf8(buf.split_off(..len)?).ok()?.to_owned());
            let session = u64::from_le_bytes(buf.split_off(..8)?.try_into().ok()?);
            let revision = u64::from_le_bytes(buf.split_off(..8)?.try_into().ok()?);
            if !valid_id(&id)
                || (&id == from) != (kind == POSITION)
                || session == 0
                || revision == 0
                || rows.iter().any(|row| row.id == id)
            {
                return None;
            }
            let data = buf.split_off(..dimensions * 4)?;
            let coordinates: Arc<[f32]> = data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|bytes| f32::from_le_bytes(*bytes))
                .collect();
            if !self.valid(&coordinates) {
                return None;
            }
            rows.push(Point {
                id,
                session,
                revision,
                coordinates,
            });
        }
        buf.is_empty().then_some(rows)
    }
}
