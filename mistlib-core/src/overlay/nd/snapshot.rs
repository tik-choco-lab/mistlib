use super::{distance_squared, NdStrategy};
use crate::engine::EngineEvent;
use crate::NodeId;
use serde::Serialize;
use std::collections::HashSet;
use std::sync::Mutex;
use web_time::Instant;

#[derive(Serialize)]
struct Node<'a> {
    id: &'a str,
    coordinates: Option<&'a [f32]>,
}

#[derive(Serialize)]
struct Position<'a> {
    coordinates: &'a [f32],
}

impl NdStrategy {
    /// Both host adapters dispatch these events after all locks are released.
    pub fn aoi_events(
        &self,
        previous: &Mutex<HashSet<NodeId>>,
        connected: &HashSet<NodeId>,
    ) -> Vec<EngineEvent> {
        self.aoi_snapshot(previous, connected, Instant::now())
    }

    pub(super) fn aoi_snapshot(
        &self,
        previous: &Mutex<HashSet<NodeId>>,
        connected: &HashSet<NodeId>,
        now: Instant,
    ) -> Vec<EngineEvent> {
        let points: Vec<_> = {
            let s = self.state.lock().unwrap();
            s.links
                .values()
                .filter_map(|link| link.last.as_ref())
                .filter(|o| {
                    connected.contains(&o.point.id)
                        && self.admitted(&o.point.id)
                        && o.fresh(now, self.ttl)
                        && s.local.as_ref().is_some_and(|local| {
                            distance_squared(local, &o.point.coordinates) <= self.radius_squared
                        })
                })
                .map(|o| o.point.clone())
                .collect()
        };
        let current: HashSet<_> = points.iter().map(|p| p.id.clone()).collect();
        let old = std::mem::replace(&mut *previous.lock().unwrap(), current.clone());
        let mut events: Vec<_> = points
            .iter()
            .filter(|p| !old.contains(&p.id))
            .map(|p| EngineEvent::AoiEntered(p.id.clone()))
            .collect();
        let mut left: Vec<_> = old.difference(&current).cloned().collect();
        left.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        events.extend(left.into_iter().map(EngineEvent::AoiLeft));
        let nodes: Vec<_> = points
            .iter()
            .map(|p| Node {
                id: &p.id.0,
                coordinates: Some(&p.coordinates),
            })
            .collect();
        events.push(EngineEvent::AoiNodesUpdated(
            serde_json::to_vec(&nodes).expect("finite ND nodes"),
        ));
        for p in points {
            let payload = serde_json::to_vec(&Position {
                coordinates: &p.coordinates,
            })
            .expect("finite ND position");
            events.push(EngineEvent::NdPositionUpdated(p.id, payload));
        }
        events
    }

    /// Connected peers without an observation have null coordinates, never an
    /// invented position at the origin.
    pub fn neighbors_json(&self, connected: &HashSet<NodeId>) -> Vec<u8> {
        self.nodes_json(connected, false).into_bytes()
    }

    /// Only include our own ID after the host supplied a valid point. Hints
    /// never appear in the public view of known positions.
    pub fn nodes_json(&self, connected: &HashSet<NodeId>, include_local: bool) -> String {
        let now = Instant::now();
        let mut ids: Vec<_> = connected.iter().filter(|id| self.admitted(id)).collect();
        ids.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let (points, local) = {
            let state = self.state.lock().unwrap();
            let points: Vec<_> = ids
                .iter()
                .map(|id| {
                    state
                        .links
                        .get(&id.0)
                        .and_then(|link| link.last.as_ref())
                        .filter(|o| o.fresh(now, self.ttl))
                        .map(|o| o.point.coordinates.clone())
                })
                .collect();
            (points, state.local.clone())
        };
        let mut nodes: Vec<_> = ids
            .iter()
            .zip(&points)
            .map(|(id, coordinates)| Node {
                id: &id.0,
                coordinates: coordinates.as_deref(),
            })
            .collect();
        if include_local && local.is_some() {
            nodes.push(Node {
                id: &self.id.0,
                coordinates: local.as_deref(),
            });
        }
        serde_json::to_string(&nodes).expect("finite ND neighbors")
    }
}
