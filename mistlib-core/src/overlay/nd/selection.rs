use super::{distance_squared, due, NdStrategy, Point, State, LIST};
use crate::{Config, ConnectionState, NodeId, OverlayAction};
use std::collections::HashSet;
use web_time::Instant;

// Keep a few bootstrap paths even outside the AOI. Additional capacity is
// available for accepting inbound links rather than fighting the remote choice.
const MIN_NEAREST: usize = 4;
const MAX_CONNECTS: usize = 3;
const NEAREST: usize = 17;
// Cap the recipients per list interval so large opt-in link tables do
// not require a full quadratic scan. All peers still receive positions.
const LIST_RECIPIENTS: usize = 32;

fn compare_points((a, left): &(f64, &Point), (b, right): &(f64, &Point)) -> std::cmp::Ordering {
    a.total_cmp(b).then_with(|| left.id.0.cmp(&right.id.0))
}

impl NdStrategy {
    pub(super) fn lists(
        &self,
        state: &mut State,
        now: Instant,
        interval: f32,
    ) -> Vec<OverlayAction> {
        let discovery = self.discovery.get().and_then(std::sync::Weak::upgrade);
        let table = discovery.as_ref().and_then(|d| d.protocols());
        let direct: Vec<_> = state
            .links
            .values()
            .filter_map(|link| link.last.as_ref())
            .filter(|o| o.fresh(now, self.ttl))
            .filter_map(|o| {
                let mut point = o.point.clone();
                if self.discovery.get().is_some() {
                    point.session = table?.nd_introduction_tag(&point.id)?;
                }
                Some(point)
            })
            .collect();
        // An empty first tick must not delay the first real introduction.
        if direct.len() < 2 || !due(&mut state.last_list, now, interval) {
            return vec![];
        }
        let mut actions = Vec::new();
        let targets = direct.len().min(LIST_RECIPIENTS);
        let start = state.list_cursor % direct.len();
        state.list_cursor = (start + targets) % direct.len();
        for peer in direct.iter().cycle().skip(start).take(targets) {
            // Send the best candidates from the recipient's point of view.
            // Relayed hints are never themselves relayed, even before expiry.
            let mut rows: Vec<_> = direct
                .iter()
                .filter(|other| other.id != peer.id)
                .map(|other| {
                    (
                        distance_squared(&peer.coordinates, &other.coordinates),
                        other,
                    )
                })
                .collect();
            // Keep list traffic near 4 KiB per peer per interval where
            // possible, while still allowing one high-dimensional record.
            let count = self.codec.list_limit();
            if rows.len() > count {
                rows.select_nth_unstable_by(count, compare_points);
                rows.truncate(count);
            }
            rows.sort_unstable_by(compare_points);
            let rows: Vec<_> = rows.into_iter().map(|(_, point)| point).collect();
            let codec = self.codec.for_link(state.links[&peer.id.0].limit);
            actions.extend(codec.send(&self.id, &peer.id, LIST, &rows));
        }
        actions
    }

    pub(super) fn select(
        &self,
        state: &State,
        local: &[f32],
        states: &[(NodeId, ConnectionState)],
        config: &Config,
        now: Instant,
    ) -> (Vec<OverlayAction>, Vec<u64>) {
        let max = self
            .capacity
            .min(config.limits.max_connection_count as usize);
        let target = max
            .saturating_sub(config.limits.reserved_connection_count as usize)
            .max(1)
            .min(max);
        let active: HashSet<_> = states
            .iter()
            .filter(|(_, status)| {
                matches!(
                    status,
                    ConnectionState::Connected
                        | ConnectionState::Connecting
                        | ConnectionState::Reconnecting
                )
            })
            .map(|(id, _)| id)
            .collect();
        // An unverified hint cannot displace a known peer or consume the
        // only available slot. Ask about near candidates in distance order.
        // Discovery enforces its own request budget and authenticated roster.
        let mut unresolved = Vec::new();
        let mut ranked: Vec<_> = state
            .links
            .values()
            .filter_map(|link| link.last.as_ref())
            .chain(state.hints.values().filter(|hint| {
                let verified = self.admitted(&hint.point.id);
                if !verified {
                    let distance = distance_squared(local, &hint.point.coordinates);
                    if distance <= self.radius_squared || state.links.len() < MIN_NEAREST {
                        unresolved.push((distance, &hint.point));
                    }
                }
                verified
            }))
            .filter(|o| o.fresh(now, self.ttl))
            .map(|o| (distance_squared(local, &o.point.coordinates), &o.point.id))
            .collect();
        ranked.sort_unstable_by(|(a, left), (b, right)| {
            a.total_cmp(b).then_with(|| left.0.cmp(&right.0))
        });
        let mut wanted: Vec<_> = ranked
            .iter()
            .take(NEAREST.min(target))
            .enumerate()
            .filter(|(i, (d, _))| *i < MIN_NEAREST || *d <= self.radius_squared)
            .map(|(_, (_, id))| *id)
            .collect();

        // Add the two adjacent known IDs on the ring when there is spare
        // capacity. This retains paths between separated spatial groups.
        if wanted.len() < target {
            let mut ids: Vec<_> = ranked.iter().map(|(_, id)| *id).collect();
            ids.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let split = ids.partition_point(|id| id.0 < self.id.0);
            for id in [
                ids[split..].first().or(ids.first()),
                ids[..split].last().or(ids.last()),
            ]
            .into_iter()
            .flatten()
            {
                if wanted.len() < target && !wanted.contains(id) {
                    wanted.push(*id);
                }
            }
        }
        let mut actions = Vec::new();
        // Never evict an unlocated bootstrap link. At capacity, replace one
        // confirmed outlier at a time and let a later tick fill the slot.
        let full = active.len() >= max;
        let replacement = wanted.iter().any(|id| !active.contains(*id));
        let trim = state.links.len() > target
            && wanted.iter().filter(|id| active.contains(**id)).count() >= MAX_CONNECTS;
        if (full && replacement) || trim {
            if let Some((_, peer)) = ranked
                .iter()
                .rev()
                .find(|(_, id)| state.links.contains_key(&id.0) && !wanted.contains(id))
            {
                actions.push(OverlayAction::Disconnect {
                    to: (*peer).clone(),
                });
            }
        }
        actions.extend(
            wanted
                .into_iter()
                .filter(|id| !active.contains(*id))
                .take(MAX_CONNECTS.min(max.saturating_sub(active.len())))
                .map(|id| OverlayAction::Connect { to: id.clone() }),
        );
        unresolved.sort_unstable_by(compare_points);
        let lookup = unresolved
            .into_iter()
            .take(NEAREST)
            .map(|(_, point)| point.session)
            .collect();
        (actions, lookup)
    }
}
