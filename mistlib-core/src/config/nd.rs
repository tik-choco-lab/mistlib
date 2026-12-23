use super::Config;
use crate::error::{MistError, Result};
use crate::overlay::nd::max_dimensions;
use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Geometry is fixed at room construction. All axes use the same unit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NdRoomConfig {
    pub dimensions: u32,
    pub aoi_range: f32,
    #[serde(default = "meters")]
    pub unit: String,
}

fn meters() -> String {
    "m".into()
}

type Rooms = BTreeMap<String, NdRoomConfig>;

// Deserializing straight into a map would silently accept conflicting definitions.
pub(super) fn rooms<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Rooms, D::Error> {
    struct UniqueRooms;
    impl<'de> Visitor<'de> for UniqueRooms {
        type Value = Rooms;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object keyed by unique room IDs")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Rooms, A::Error> {
            let mut result = Rooms::new();
            while let Some((id, room)) = map.next_entry()? {
                if result.insert(id, room).is_some() {
                    return Err(A::Error::custom("duplicate room in ndRooms"));
                }
            }
            Ok(result)
        }
    }
    d.deserialize_map(UniqueRooms)
}

pub(super) fn optional_rooms<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Rooms>, D::Error> {
    rooms(d).map(Some)
}

impl Config {
    /// Also used by hosts that deserialize the full JSON structure directly.
    pub fn validate_nd_rooms(&self) -> Result<()> {
        if self.nd_rooms.is_empty() {
            return Ok(());
        }
        if !self.signaling.mode.is_nostr() {
            return Err(MistError::Config("ndRooms requires Nostr discovery".into()));
        }
        let ttl = self.limits.expire_node_seconds;
        if !ttl.is_finite() || ttl <= 1.0 || web_time::Duration::try_from_secs_f32(ttl).is_err() {
            return Err(MistError::Config(
                "ndRooms requires expireSeconds longer than one tick (1 s)".into(),
            ));
        }
        if self.limits.max_connection_count == 0 {
            return Err(MistError::Config(
                "ndRooms requires maxConnectionCount > 0".into(),
            ));
        }
        let max = max_dimensions(self.limits.max_message_bytes);
        for (id, room) in &self.nd_rooms {
            if id.trim().is_empty() {
                return Err(MistError::Config("empty room ID in ndRooms".into()));
            }
            if room.dimensions == 0 || room.dimensions > max {
                return Err(MistError::Config(format!(
                    "ndRooms dimensions must be positive and fit one record (maximum {max} for maxMessageBytes={})",
                    self.limits.max_message_bytes
                )));
            }
            let capacity = crate::overlay::nd::capacity(room.dimensions as usize);
            if self.limits.max_connection_count as usize > capacity {
                return Err(MistError::Config(format!(
                    "ndRooms maxConnectionCount exceeds {capacity} for {} dimensions",
                    room.dimensions
                )));
            }
            if !room.aoi_range.is_finite() || room.aoi_range <= 0.0 {
                return Err(MistError::Config(
                    "ndRooms aoiRange must be finite and positive".into(),
                ));
            }
            if room.unit.is_empty()
                || room.unit.len() > 64
                || room
                    .unit
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(MistError::Config(
                    "ndRooms unit must be 1..64 bytes without whitespace or control characters"
                        .into(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nd_rooms_are_explicit_and_round_trip_in_both_config_forms() {
        let mut cfg = Config::default();
        assert!(!cfg.to_json_string().contains("ndRooms"));
        cfg.update_from_json(r#"{"ndRooms":{"a":{"dimensions":3,"aoiRange":5},"b":{"dimensions":37,"aoiRange":0.2,"unit":"km"}}}"#).unwrap();
        assert_eq!(cfg.nd_rooms["a"].unit, "m");
        assert_eq!(cfg.nd_rooms["b"].dimensions, 37);
        for data in [cfg.to_json_string(), serde_json::to_string(&cfg).unwrap()] {
            let mut restored = Config::default();
            restored.update_from_json(&data).unwrap();
            assert_eq!(restored.nd_rooms, cfg.nd_rooms);
        }
        cfg.update_from_json(r#"{"ndRooms":{}}"#).unwrap();
        assert!(cfg.nd_rooms.is_empty());
    }

    #[test]
    fn invalid_nd_config_is_atomic_including_later_budget_changes() {
        let mut cfg = Config::default();
        cfg.update_from_json(r#"{"ndRooms":{"a":{"dimensions":113,"aoiRange":5}}}"#)
            .unwrap();
        let old = cfg.to_json_string();
        for invalid in [
            r#"{"ndRooms":null}"#,
            r#"{"ndRooms":{"a":{"dimensions":0,"aoiRange":5}}}"#,
            r#"{"ndRooms":{"a":{"dimensions":4294967295,"aoiRange":5}}}"#,
            r#"{"ndRooms":{"a":{"dimensions":1.5,"aoiRange":5}}}"#,
            r#"{"ndRooms":{"a":{"dimensions":4,"aoiRange":0}}}"#,
            r#"{"ndRooms":{"a":{"dimensions":4,"aoiRange":7,"unit":""}}}"#,
            r#"{"ndRooms":{"a":{"dimensions":1,"aoiRange":5},"a":{"dimensions":2,"aoiRange":8}}}"#,
            r#"{"ndRooms":{"":{"dimensions":4,"aoiRange":7}}}"#,
            r#"{"ndRooms":{"a":{"dimensions":4,"aoiRange":7,"typo":true}}}"#,
            r#"{"maxMessageBytes":512}"#,
            r#"{"maxConnectionCount":0}"#,
            r#"{"expireSeconds":1}"#,
            r#"{"signaling":{"mode":"websocket"}}"#,
        ] {
            assert!(cfg.update_from_json(invalid).is_err(), "{invalid}");
            assert_eq!(cfg.to_json_string(), old);
        }
        cfg.nd_rooms.get_mut("a").unwrap().aoi_range = f32::INFINITY;
        assert!(cfg.validate_nd_rooms().is_err());
    }
}
